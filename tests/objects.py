"""Run with 8.0, 8.4 or an absolute MySQL bin directory. See docs/objects.md."""
import hashlib
import os
import subprocess as sp
import triggers as lab
from triggers import auth, check, empty, export, load, sql

FLAG = "--objects"
GRANTS = "REFERENCES, SHOW VIEW, CREATE VIEW, ALTER"
TRIGGERS = """SELECT trigger_name,event_manipulation,event_object_table,action_order,
    action_statement,action_timing,sql_mode,definer,character_set_client,
    collation_connection,database_collation FROM information_schema.triggers
    WHERE trigger_schema='shop' ORDER BY trigger_name"""
VIEWS = """SELECT view_name,table_schema,table_name FROM information_schema.view_table_usage
    WHERE view_schema='shop' ORDER BY view_name"""
KEYS = """SELECT table_name,constraint_name,column_name,ordinal_position,
    referenced_table_schema,referenced_table_name,referenced_column_name
    FROM information_schema.key_column_usage WHERE table_schema='shop'
    AND referenced_table_name IS NOT NULL ORDER BY constraint_name,ordinal_position"""
ROWS = ["SELECT * FROM shop." + t + " ORDER BY 1,2" for t in
        ("child", "parent", "bag", "unused", "z", "a")]


def equal(query):
    assert sql(lab.src, query) == sql(lab.dst, query), query


def reject(sock, query):
    result = sp.run(["mysql", "--no-defaults", "-uroot", "-S", sock],
                    input=query, text=True, capture_output=True, timeout=15)
    assert result.returncode and "ERROR 1452" in result.stderr, result.stderr


def happy(name, *options):
    export(name, *options, FLAG)
    folder = lab.work / name
    check(load, folder, "--dry-run", FLAG)
    before = sql(lab.dst, "SHOW GRANTS FOR owner@localhost")
    out = check(load, folder, "--execute", *auth(lab.dst), FLAG)
    assert "verified 3 triggers" in out and "2 views verified" in out and "2 foreign keys verified" in out
    assert before == sql(lab.dst, "SHOW GRANTS FOR owner@localhost")
    for query in [*ROWS, TRIGGERS, VIEWS, KEYS, "SHOW CREATE DATABASE shop"]:
        equal(query)
    for table in ("child", "parent", "bag", "unused"):
        equal("SHOW CREATE TABLE shop." + table)
    for view in ("z", "a"):
        equal("SHOW CREATE VIEW shop." + view)
    for name_ in ("first_z", "second_a", "upd"):
        query = "SHOW CREATE TRIGGER shop." + name_
        assert sql(lab.src, query).rsplit("\t", 1)[0] == sql(lab.dst, query).rsplit("\t", 1)[0]
    for sock in (lab.src, lab.dst):
        assert sql(sock, "SELECT n FROM shop.a ORDER BY id") == "5\n18"
        reject(sock, "INSERT INTO shop.child VALUES (3,1,99,5)")
        assert sql(sock, """USE shop; START TRANSACTION;
            INSERT INTO child VALUES(3,1,2,6);
            UPDATE child SET n=4 WHERE id=2;
            SELECT n FROM a ORDER BY id; ROLLBACK""") == "5\n22\n21"
    sql(lab.dst, "DROP DATABASE shop")
    print(name, "identical rows, definitions, dependencies, grants and DML")


def failure_cases():
    folder = lab.work / "plain"
    args = [load, folder, "--execute", *auth(lab.dst)]
    for flags in [[], ["--views"], ["--triggers"], ["--foreign-keys"],
                  ["--threads", "2", FLAG], ["--views", FLAG], ["--resume", "receipt", FLAG]]:
        check(*args, *flags, fail=True)
    if "OLD_LOADER" in os.environ:
        for flags in [[], [FLAG], ["--views"], ["--triggers"]]:
            check(os.environ["OLD_LOADER"], *args[1:], *flags, fail=True)
    for privilege in ("TRIGGER", "UPDATE", "REFERENCES", "ALTER", "CREATE VIEW", "SHOW VIEW"):
        sql(lab.dst, f"REVOKE {privilege} ON *.* FROM owner@localhost")
        check(*args, FLAG, fail=True)
        empty()
        sql(lab.dst, f"GRANT {privilege} ON *.* TO owner@localhost")
    index = folder / "objects.manifest"
    manifest = index.read_bytes()
    for path in [index, folder / "views.json", folder / "triggers.json",
                 folder / "shop.bag.00019.objects.native.sql"]:
        original = path.read_bytes()
        path.write_bytes(original[:-1])
        check(*args, FLAG, fail=True)
        path.write_bytes(original)
        empty()

    def forged(name, old, new, reason):
        path = folder / name
        data = path.read_bytes()
        modified = data.replace(old, new)
        assert modified != data
        def record(buf):
            return f"{hashlib.sha256(buf).hexdigest()} {len(buf)}".encode()
        path.write_bytes(modified)
        index.write_bytes(manifest.replace(record(data), record(modified)))
        assert reason in check(load, folder, "--dry-run", FLAG, fail=True)
        check(*args, FLAG, fail=True)
        empty()
        path.write_bytes(data)
        index.write_bytes(manifest)

    forged("views.json", b"`child`", b"`a`", "cyclic")
    forged("triggers.json", b"NEW.n*3", b"NEW.n; CALL p()", "assignment")
    forged("shop.child-schema.objects.native.sql", b"REFERENCES `parent`", b"REFERENCES `absent`", "referenced")
    forged("shop.bag.00019.objects.native.sql", b"VALUES (", b"VALUES (SLEEP(1),", "invalid")
    print("offline corruption, rehashed bad dependencies and permissions rejected before DDL")

    with sp.Popen([*args, FLAG], stdout=sp.PIPE, stderr=sp.PIPE, text=True) as proc:
        try:
            for _ in range(300):
                assert proc.poll() is None
                try:
                    if int(sql(lab.dst, "SELECT COUNT(*) FROM shop.bag")):
                        break
                except AssertionError:
                    pass
            else:
                raise AssertionError("never reached data phase")
            cid = sql(lab.dst, "SELECT IS_USED_LOCK('myloader-rs.restore')")
            assert cid.isdigit()
            sql(lab.dst, "KILL CONNECTION " + cid)
            _, err = proc.communicate(timeout=15)
            assert proc.returncode and "Discard" in err, err
        finally:
            if proc.poll() is None:
                proc.kill()
    assert not sql(lab.dst, TRIGGERS) and not sql(lab.dst, VIEWS)
    check(*args, FLAG, fail=True)
    sql(lab.dst, "DROP DATABASE shop")
    print("disconnected loader leaves partial tables without triggers and refuses retry")

    sql(lab.src, "SET SESSION foreign_key_checks=0; INSERT INTO shop.child VALUES(4,7,8,6)")
    export("orphan", FLAG)
    err = check(load, lab.work / "orphan", "--execute", *auth(lab.dst), FLAG, fail=True)
    assert "foreign key ALTER failed" in err and "Discard" in err, err
    assert not sql(lab.dst, TRIGGERS) and not sql(lab.dst, VIEWS)
    sql(lab.dst, "DROP DATABASE shop")
    print("orphan rejected during checked ALTER")


def subsets():
    # All proper subsets, including a database with no dependent objects.
    src, dst = lab.src, lab.dst
    for mask in range(7):
        sql(src, """CREATE DATABASE shop; USE shop;
            CREATE TABLE t (id INT PRIMARY KEY, n INT);
            INSERT INTO t VALUES(1,1)""")
        if mask & 1:
            sql(src, "ALTER TABLE shop.t ADD CONSTRAINT fk FOREIGN KEY(n) REFERENCES shop.t(id)")
        if mask & 2:
            sql(src, """USE shop; SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;
                CREATE DEFINER=owner@localhost SQL SECURITY INVOKER VIEW v AS SELECT n FROM t""")
        if mask & 4:
            sql(src, """USE shop; SET NAMES utf8mb4 COLLATE utf8mb4_bin;
                CREATE DEFINER=owner@localhost TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.n=1""")
        name = f"subset{mask}"
        export(name, FLAG)
        check(load, lab.work / name, "--dry-run", FLAG)
        check(load, lab.work / name, "--execute", *auth(dst), FLAG)
        for query in [KEYS, VIEWS, TRIGGERS, "SELECT * FROM shop.t", "SHOW CREATE TABLE shop.t"]:
            equal(query)
        sql(dst, "DROP DATABASE shop")
        if mask in (0, 1, 2, 3, 4) and "OLD_DUMPER" in os.environ:
            flags = [[], ["--foreign-keys"], ["--views"], ["--views"], ["--triggers"]][mask]
            folder = lab.work / f"legacy{mask}"
            check(os.environ["OLD_DUMPER"], folder, "--database", "shop",
                  *auth(src), "--rows-per-file", "500", *flags)
            check(load, folder, "--dry-run", *flags)
            check(load, folder, "--execute", *auth(dst), *flags)
            for query in [KEYS, VIEWS, TRIGGERS, "SELECT * FROM shop.t"]:
                equal(query)
            sql(dst, "DROP DATABASE shop")
        sql(src, "DROP DATABASE shop")
    print("all proper subsets passed")


def exercise():
    src, dst = lab.src, lab.dst
    for sock in (src, dst):
        sql(sock, f"GRANT {GRANTS} ON *.* TO owner@localhost")
        assert sql(sock, "SELECT @@lower_case_table_names") == "0"
    subsets()
    sql(src, """CREATE DATABASE shop; USE shop;
        CREATE TABLE parent (x INT, y INT, child_id INT, PRIMARY KEY(x,y));
        CREATE TABLE child (id INT PRIMARY KEY, x INT, y INT, n BIGINT NOT NULL);
        CREATE TABLE bag (k INT, n INT);
        CREATE TABLE unused (k INT, n INT);
        INSERT INTO parent VALUES(1,2,1);
        INSERT INTO child VALUES(1,1,2,5)""")
    sql(src, """USE shop;
        ALTER TABLE child ADD CONSTRAINT cp FOREIGN KEY(x,y) REFERENCES parent(x,y) ON UPDATE CASCADE;
        ALTER TABLE parent ADD CONSTRAINT pc FOREIGN KEY(child_id) REFERENCES child(id) ON DELETE SET NULL;
        SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;
        CREATE DEFINER=owner@localhost SQL SECURITY INVOKER VIEW z AS SELECT id,n FROM child;
        CREATE DEFINER=owner@localhost SQL SECURITY INVOKER VIEW a AS SELECT id,n FROM z;
        SET NAMES utf8mb4 COLLATE utf8mb4_bin;
        SET sql_mode='STRICT_ALL_TABLES';
        CREATE DEFINER=owner@localhost TRIGGER first_z BEFORE INSERT ON child FOR EACH ROW SET NEW.n=NEW.n+1;
        SET sql_mode='';
        CREATE DEFINER=owner@localhost TRIGGER second_a BEFORE INSERT ON child FOR EACH ROW SET NEW.n=NEW.n*3;
        CREATE DEFINER=owner@localhost TRIGGER upd BEFORE UPDATE ON child FOR EACH ROW SET NEW.n=OLD.n+NEW.n;
        INSERT INTO child VALUES(2,1,2,5);
        SET cte_max_recursion_depth=11000;
        INSERT INTO bag WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM s WHERE n<10000)
            SELECT n DIV 4, NULL FROM s""")
    for i, flags in enumerate([[], ["--foreign-keys"], ["--views"], ["--triggers"], ["--views", "--triggers"]]):
        if "OLD_DUMPER" in os.environ:
            err = check(os.environ["OLD_DUMPER"], lab.work / f"old{i}", "--database", "shop",
                        *auth(src), "--rows-per-file", "500", *flags, fail=True)
            print("baseline", flags, err.splitlines()[0])
        export(f"reject{i}", *flags, fail=True)
    export("blind", FLAG, user="limited", fail=True)
    sql(src, "CREATE PROCEDURE shop.p() SELECT 1")
    export("routine", FLAG, fail=True)
    sql(src, "DROP PROCEDURE shop.p; CREATE TABLE shop.m(n INT) ENGINE=MyISAM")
    export("mixed", FLAG, fail=True)
    sql(src, "DROP TABLE shop.m")
    happy("plain")
    happy("gzip", "--compress", "gzip")
    happy("zstd", "--compress", "zstd")
    failure_cases()


lab.run(exercise, "--lower-case-table-names=0")
