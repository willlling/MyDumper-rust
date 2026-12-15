"""After cargo build --locked, run with MySQL 8 binaries on PATH."""
from pathlib import Path
import subprocess as sp
import tempfile

import resume as r
from resume import sql, ENV, command, reject, reseal


def dump(port, path, *options):
    return ["target/debug/mydumper-rs", path, "--database", "demo", "--port", str(port),
            "--rows-per-file", "2", *options]


def fixture(port):
    sql(port, """CREATE DATABASE demo;
    SET sql_mode='';
    CREATE TABLE demo.a (
      id INT PRIMARY KEY INVISIBLE,
      x INT, v INT AS (x + y) VIRTUAL,
      y INT INVISIBLE DEFAULT 7,
      g BIGINT AS (v * 3) STORED INVISIBLE,
      bytes VARBINARY(20) INVISIBLE DEFAULT X'4142',
      stamp TIMESTAMP INVISIBLE DEFAULT '2024-02-29 12:30:00',
      changed TIMESTAMP INVISIBLE DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
      cost DECIMAL(9,2) DEFAULT 1.25,
      total DECIMAL(15,2) AS (cost * y) STORED,
      KEY by_v(v), KEY by_g(g)
    ) ENGINE=InnoDB;
    SET timestamp=1710000000;
    INSERT INTO demo.a(id,x,y,bytes,stamp) VALUES
      (1,5,4,X'00ff','2024-02-29 01:02:03'),(2,NULL,NULL,NULL,NULL);
    CREATE TABLE demo.explicit_key (
      my_row_id INT NOT NULL AUTO_INCREMENT INVISIBLE PRIMARY KEY, n INT,
      j JSON INVISIBLE, flag BIT(9) INVISIBLE DEFAULT b'1', yr YEAR INVISIBLE DEFAULT 2024,
      label VARCHAR(12) CHARACTER SET latin1 INVISIBLE DEFAULT 'abc'
    ) ENGINE=InnoDB;
    INSERT INTO demo.explicit_key(my_row_id,n,j,flag,yr,label)
      VALUES(40,1,JSON_ARRAY(5),511,1999,X'80E9');
    CREATE TABLE demo.bag (
      n INT, secret INT INVISIBLE DEFAULT 11, z INT AS (n - secret) STORED
    ) ENGINE=InnoDB;
    INSERT INTO demo.bag(n,secret) VALUES(3,9),(3,9),(3,8),(NULL,NULL);
    """)
    # Even with metadata visibility disabled, never silently omit a GIPK.
    for i, (ddl, error) in enumerate([
        ("x INT, g TINYINT AS (x + 1) STORED); INSERT INTO demo.bad(x) VALUES (200)", "generated result"),
        ("x TIMESTAMP, g INT AS (HOUR(x)))", "generated expression"),
        ("x CHAR(4), g INT AS (LENGTH(x)))", "generated expression"),
        ("x INT UNSIGNED, g INT AS (x - 1))", "generated expression"),
        ("x INT, g DOUBLE AS (x + 1))", "generated expression"),
        ("x INT, p POINT INVISIBLE)", "unsupported"),
        ("x INT, p DATE INVISIBLE DEFAULT (CURRENT_DATE))", "invalid temporal"),
        ("x INT, p INT INVISIBLE DEFAULT (1+2))", "invisible default"),
        ("x INT, p JSON INVISIBLE DEFAULT (JSON_ARRAY()))", "invisible default"),
        ("x INT, p FLOAT INVISIBLE, q POINT INVISIBLE)", "unsupported"),
        ("my_row_id BIGINT UNSIGNED AUTO_INCREMENT INVISIBLE PRIMARY KEY,x INT)", "generated invisible primary key"),
        ("x INT)", "generated invisible primary key"),
    ]):
        gipk = ddl == "x INT)"
        setup = ("SET GLOBAL show_gipk_in_create_table_and_information_schema=OFF;"
                 "SET SESSION sql_generate_invisible_primary_key=ON;" if gipk else "")
        sql(port, f"SET sql_mode=''; {setup} CREATE TABLE demo.bad ({ddl}")
        path = r.work / f"bad{i}"
        reject(dump(port, path), error)
        assert (path / "dump.partial").exists() and not (path / "mydumper-rs.manifest").exists()
        sql(port, "DROP TABLE demo.bad")


def snapshot(port):
    return sql(port, """SET time_zone='+00:00';
    SHOW CREATE TABLE demo.explicit_key;
    SELECT my_row_id,n,HEX(j),HEX(flag),yr,HEX(label) FROM demo.explicit_key;
    SHOW CREATE TABLE demo.a; SHOW CREATE TABLE demo.bag;
    SELECT index_name,seq_in_index,column_name,is_visible FROM information_schema.statistics
      WHERE table_schema='demo' ORDER BY table_name,index_name,seq_in_index;
    SELECT * FROM demo.a ORDER BY id;
    SELECT id,x,v,y,g,HEX(bytes),UNIX_TIMESTAMP(stamp),UNIX_TIMESTAMP(changed),cost,total FROM demo.a ORDER BY id;
    SELECT n,secret,z,COUNT(*) FROM demo.bag GROUP BY n,secret,z ORDER BY n,secret;
    SELECT id FROM demo.a FORCE INDEX (by_g) WHERE g=27;
    SELECT id FROM demo.a FORCE INDEX (by_v) WHERE v=9;
    SET sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';
    START TRANSACTION;
    SET timestamp=1720000000;
    INSERT INTO demo.a(id,x) VALUES (3,2);
    UPDATE demo.a SET y=12 WHERE id=1;
    SELECT id,x,v,y,g,HEX(bytes),UNIX_TIMESTAMP(stamp),UNIX_TIMESTAMP(changed),cost,total FROM demo.a ORDER BY id;
    ROLLBACK;""")


def run(source, target, codec, expected):
    path = r.work / "dump"
    options = [] if codec == "plain" else ["--compress", codec, "--threads", "2",
                                            "--allow-global-read-lock", "--split-primary-key"]
    sp.run(dump(source, path, *options), env=ENV, check=True)
    normal = ["target/debug/myloader-rs", path, "--execute", "--port", str(target),
              "--login-path", "native"]
    batch = normal + ["--batch-native", "--threads", "2"]
    if codec == "plain":
        sql(target, "SET GLOBAL sql_generate_invisible_primary_key=ON")
        for args in [normal, batch, command(target, "--resumable")]:
            reject(args, "automatic invisible keys")
        sql(target, "SET GLOBAL sql_generate_invisible_primary_key=OFF")
        chunk = next(path.glob("demo.a.00000.native.sql"))
        rows = chunk.read_bytes()
        assert rows.count(b"(`id`,`x`,`y`,`bytes`,`stamp`,`changed`,`cost`)") == 2
        for wrong in [b"`g`", b"`x`", b"`missing`"]:
            with reseal(chunk, rows.replace(b"`y`", wrong)):
                reject(batch, "batch preflight")
                reject(command(target, "--resumable"), "native preflight")
                assert not (r.work / "receipt").exists()
    for args in [normal, batch]:
        sp.run(args, env=ENV, check=True)
        actual = snapshot(target)
        assert actual == expected, (actual, expected)
        sql(target, "DROP DATABASE demo")
    r.disconnect(target, "mid", committed=1 if codec == "plain" else 2)
    sql(target, "UPDATE demo.a SET changed=changed,bytes=X'01' WHERE id=1")
    reject(command(target), "target row content mismatch: a")
    sql(target, "UPDATE demo.a SET changed=changed,bytes=X'00ff' WHERE id=1")
    for _ in range(2):
        sp.run(command(target), env=ENV, check=True)
        assert snapshot(target) == expected
    sql(target, "UPDATE demo.bag SET secret=8 WHERE secret=9 LIMIT 1")
    reject(command(target), "target row content mismatch: bag")
    sql(target, "DROP DATABASE demo; DROP DATABASE _myloader_rs_v1")
    print(codec, "DDL, visibility, indexes, defaults, writes, batch and resume passed")


with tempfile.TemporaryDirectory() as tmp:
    base = Path(tmp)
    ENV.update(HOME=tmp, MYSQL_TEST_LOGIN_FILE=str(base / ".mylogin.cnf"))
    sp.run(["mysql_config_editor", "set", "--login-path=native", "--user=root", "--password"],
           input=r.PASSWORD + "\n", text=True, env=ENV, start_new_session=True, check=True)
    with r.server(base / "source", "+08:00") as src, r.server(base / "target", "-07:00") as dst:
        print(sql(src, "SELECT VERSION()"), sql(dst, "SELECT VERSION()"))
        r.work = base
        fixture(src)
        expected = snapshot(src)
        r.account(dst)
        for mode in ("plain", "gzip", "zstd"):
            r.work = base / mode
            r.work.mkdir()
            run(src, dst, mode, expected)
