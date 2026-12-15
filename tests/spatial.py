"""Run after cargo build --locked with MySQL 8 server and client tools on PATH."""
from pathlib import Path
import subprocess as sp
import tempfile

import resume as r
from resume import ENV, command, reject, reseal, sql

fixture = """
CREATE DATABASE demo;
CREATE TABLE demo.a (
 id INT PRIMARY KEY, p POINT NOT NULL SRID 4326, g GEOMETRY,
 l LINESTRING SRID 0, poly POLYGON, mp MULTIPOINT, ml MULTILINESTRING,
 mpoly MULTIPOLYGON, gc GEOMETRYCOLLECTION, SPATIAL INDEX idx_p(p)
) ENGINE=InnoDB;
INSERT INTO demo.a VALUES
 (1,ST_GeomFromText('POINT(23.123456789123456 132.12345678912345)',4326),
 POINT(10,20), ST_GeomFromText('LINESTRING(-1 3,2 5)'),
 ST_GeomFromText('POLYGON((0 0,8 0,8 8,0 0),(3 1,4 2,4 1,3 1))'),
 ST_GeomFromText('MULTIPOINT((1 2),(2 3))'),
 ST_GeomFromText('MULTILINESTRING((1 2,2 3),(0 0,2 3))'),
 ST_GeomFromText('MULTIPOLYGON(((0 0,2 0,2 2,0 0)))'),
 ST_GeomFromText('GEOMETRYCOLLECTION(POINT(0 0),LINESTRING(0 0,2 3))')),
 (2,ST_GeomFromText('POINT(-122.42 37.77)',4326,'axis-order=long-lat'),
 ST_GeomFromText('POINT(10 20)',4326),NULL,NULL,NULL,NULL,NULL,
 ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'));
CREATE TABLE demo.bag (id INT PRIMARY KEY, v GEOMETRY SRID 4326);
INSERT INTO demo.bag SELECT id,p FROM demo.a;
INSERT INTO demo.bag VALUES(3,NULL),
 (4,ST_GeomFromText('MULTIPOINT((22 121),(23 122))',4326)),
 (5,ST_GeomFromText('LINESTRING(22 121,23 122)',4326)),
 (6,ST_GeomFromText('POLYGON((22 121,22 122,23 122,22 121))',4326));
"""


def values(names):
    return ",".join(f"{c} IS NULL,HEX({c}),ST_SRID({c}),HEX(ST_AsWKB({c})),"
                    f"ST_GeometryType({c}),ST_AsText({c})" for c in names.split())


axes = "SELECT ST_Longitude(p),ST_Latitude(p) FROM demo.a ORDER BY id"
snapshot = f"""
SHOW CREATE TABLE demo.a;
SHOW CREATE TABLE demo.bag;
SELECT table_name,column_name,srs_id FROM information_schema.columns
 WHERE table_schema='demo' ORDER BY table_name,ordinal_position;
SELECT index_name,column_name,index_type FROM information_schema.statistics
 WHERE table_schema='demo' AND index_name='idx_p';
{axes};
SELECT id,{values('p g l poly mp ml mpoly gc')} FROM demo.a ORDER BY id;
SELECT id,{values('v')} FROM demo.bag ORDER BY id;
"""


def dump(port, path, *options):
    return ["target/debug/mydumper-rs", path, "--database", "demo", "--port", str(port),
            "--rows-per-file", "2", *options]


def run(src, dst, codec, expected):
    directory = r.work / "dump"
    options = [] if codec == "plain" else ["--compress", codec, "--threads", "2",
                                            "--allow-global-read-lock", "--split-primary-key"]
    sp.run(dump(src, directory, *options), env=ENV, check=True)
    normal = ["target/debug/myloader-rs", directory, "--execute", "--port", str(dst),
              "--login-path", "spatial"]
    batch = normal + ["--batch-native", "--threads", "2"]
    reject(["target/debug/myloader-rs", directory, "--execute", "--port", str(dst),
            "-B", "remapped"], "unsupported native table DDL")
    assert not sql(dst, "SHOW DATABASES LIKE 'remapped'")
    chunk = next(directory.glob("demo.a.00000.native.sql*"))
    data = chunk.read_bytes()
    chunk.write_bytes(data[:-1])
    reject(normal, "manifest")
    chunk.write_bytes(data)
    if codec == "plain":
        prefix = b"X'e61000000101000000"
        assert prefix in data
        for bad in [b"X'000000000101000000", b"X'e61000000102000000",
                    b"X'e61000000001000000", b"X'e61000000101000000ff", b"POINT(1,2)"]:
            with reseal(chunk, data.replace(prefix, bad, 1)):
                reject(normal, "spatial preflight")
                reject(batch, "batch preflight")
                reject(command(dst, "--resumable"), "native preflight")
        schema = directory / "demo.a-schema.native.sql"
        assert b"SRID 4326" in schema.read_bytes()
        with reseal(schema, schema.read_bytes().replace(b"SRID 4326", b"SRID 3857")):
            reject(normal, "invalid native schema")
            reject(batch, "invalid native schema")
            reject(command(dst, "--resumable"), "native preflight")
        assert not sql(dst, "SHOW DATABASES LIKE '_myloader_rs_v1'")
        assert not (r.work / "receipt").exists()
        assert not sql(dst, "SHOW DATABASES LIKE 'demo'")
    for args in [normal, batch]:
        sp.run(args, env=ENV, check=True)
        assert sql(dst, snapshot) == expected
        sql(dst, "DROP DATABASE demo")

    committed = len(list(directory.glob("demo.a.*.native.sql*")))
    r.disconnect(dst, "mid", committed=committed)
    assert sql(dst, "SELECT COUNT(*) FROM demo.bag") == "0"
    for expr in ["ST_SRID(g,4326)", "POINT(20,10)", "NULL"]:
        sql(dst, f"UPDATE demo.a SET g={expr} WHERE id=1")
        r.unchanged_on_rejection(dst, expr, "target row content mismatch: a",
                                 "SELECT COUNT(*) FROM demo.bag")
        sql(dst, "UPDATE demo.a SET g=POINT(10,20) WHERE id=1")
    for _ in range(2):
        sp.run(command(dst), env=ENV, check=True)
        assert sql(dst, snapshot) == expected
    sql(dst, "DROP DATABASE demo; DROP DATABASE _myloader_rs_v1")
    print(codec, "spatial DDL, index, bytes, WKB, SRID, axes, NULL and resume passed")


with tempfile.TemporaryDirectory() as tmp:
    base = Path(tmp)
    ENV.update(HOME=tmp, MYSQL_TEST_LOGIN_FILE=str(base / ".mylogin.cnf"))
    sp.run(["mysql_config_editor", "set", "--login-path=spatial", "--user=root", "--password"],
           input=r.PASSWORD + "\n", text=True, env=ENV, start_new_session=True, check=True)
    with r.server(base / "source") as source, r.server(base / "target") as target:
        print(sql(source, "SELECT VERSION()"), sql(target, "SELECT VERSION()"))
        sql(source, fixture)
        sql(source, "CREATE TABLE demo.bad(p POINT SRID 3857)")
        reject(dump(source, base / "bad"), "unsupported spatial declaration")
        sql(source, "DROP TABLE demo.bad; UPDATE demo.a SET g=ST_SRID(g,3857) WHERE id=1")
        reject(dump(source, base / "value"), "unsupported SRID")
        sql(source, "UPDATE demo.a SET g=POINT(10,20) WHERE id=1")
        for path in [base / "bad", base / "value"]:
            assert (path / "dump.partial").exists() and not (path / "mydumper-rs.manifest").exists()
        expected_snapshot = sql(source, snapshot)
        assert "idx_p\tp\tSPATIAL" in expected_snapshot
        print(sql(source, axes))
        lon, lat = map(float, sql(source, axes).splitlines()[1].split())
        assert abs(lon + 122.42) < 1e-12 and abs(lat - 37.77) < 1e-12
        r.account(target)
        for mode in ("plain", "gzip", "zstd"):
            r.work = base / mode
            r.work.mkdir()
            run(source, target, mode, expected_snapshot)
