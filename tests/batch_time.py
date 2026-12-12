"""Only called with the private source and empty target from mysql8.sh."""
import hashlib
from pathlib import Path
import subprocess
import sys

source, target, directory = sys.argv[1:]
dump = Path(directory)
dump.mkdir()
mode = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';\n"
utc = "SET SESSION time_zone='+00:00';\n"
defaults = "SET SESSION explicit_defaults_for_timestamp=1;\n"


def sql(port, query):
    return subprocess.check_output([
        "mysql", "--no-defaults", "--login-path=ci", "--protocol=TCP", "-h127.0.0.1",
        "-P" + port, "--skip-reconnect", "-BNr", "-e", query], text=True)


def snapshot(port):
    return sql(port, utc + """
        SHOW CREATE DATABASE bt;
        SHOW TABLES FROM bt;
        SHOW CREATE TABLE bt.a;
        SELECT * FROM bt.a;
        SHOW CREATE TABLE bt.z;
        SELECT *, UNIX_TIMESTAMP(ts), UNIX_TIMESTAMP(u), MICROSECOND(w), TIME_TO_SEC(span)
            FROM bt.z ORDER BY id;
        START TRANSACTION;
        SET timestamp=1700000000;
        INSERT INTO bt.z(id) VALUES(99);
        SELECT UNIX_TIMESTAMP(ts),UNIX_TIMESTAMP(u) FROM bt.z WHERE id=99;
        SET timestamp=1700000001;
        UPDATE bt.z SET d='2020-01-01' WHERE id=99;
        SELECT UNIX_TIMESTAMP(ts),UNIX_TIMESTAMP(u) FROM bt.z WHERE id=99;
        ROLLBACK""")


assert sql(source, "SELECT @@time_zone").strip() == "+09:00"
assert sql(target, "SELECT @@time_zone").strip() == "-07:00"
sql(source, """CREATE DATABASE bt;
    CREATE TABLE bt.a (n INT) ENGINE=InnoDB;
    INSERT INTO bt.a VALUES (8);
    CREATE TABLE bt.z (id INT PRIMARY KEY, d DATE, w DATETIME(6), span TIME(6),
        ts TIMESTAMP(6) NULL DEFAULT '2020-02-01 09:00:00.123456',
        u TIMESTAMP(6) NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6)
    ) ENGINE=InnoDB;
    INSERT INTO bt.z VALUES
    (1,'2024-02-29','1950-01-01 09:00:00.123456','-125:01:02.345678','2024-03-01 00:00:00.123456',NULL),
    (2,NULL,NULL,NULL,NULL,NULL),
    (3,NULL,NULL,NULL,'2024-03-01 09:00:00.654321','2000-01-01 09:00:00.000000')""")
expected = snapshot(source)
assert '1709218800.123456' in expected and '1700000001.000000' in expected

# Generate the wire format without requiring a temporal-capable exporter.
def ddl(query):
    return sql(source, utc + query).split("\t", 1)[1].rstrip("\n") + ";\n"


def write(stem, text):
    file = dump / ("bt" + stem + ".native.sql")
    file.write_text(mode + text)
    return file


write("-schema-create", ddl("SHOW CREATE DATABASE bt"))
write(".a-schema", ddl("SHOW CREATE TABLE bt.a"))
schema = write(".z-schema", utc + defaults + ddl("SHOW CREATE TABLE bt.z"))
write(".a.00000", "INSERT INTO `a` (`n`) VALUES (8);\n")
prefix = "INSERT INTO `z` (`id`,`d`,`w`,`span`,`ts`,`u`) VALUES "
write(".z.00000", utc + prefix +
      "(1,'2024-02-29','1950-01-01 09:00:00.123456','-125:01:02.345678','2024-02-29 15:00:00.123456',NULL);\n"
      + prefix + "(2,NULL,NULL,NULL,NULL,NULL);\n")
last = write(".z.00001", utc + prefix +
             "(3,NULL,NULL,NULL,'2024-03-01 00:00:00.654321','2000-01-01 00:00:00.000000');\n")


def restore():
    files = sorted(dump.glob("*.sql"), key=lambda f: ("-schema" not in f.name, f.name))
    lines = ["mydumper-rs v1 sha256\n"]
    for file in files:
        data = file.read_bytes()
        lines.append(f"{hashlib.sha256(data).hexdigest()} {len(data)} {file.name}\n")
    (dump / "mydumper-rs.manifest").write_text("".join(lines) + f"complete {len(files)}\n")
    return subprocess.run(["target/debug/myloader-rs", dump, "--execute", "--port", target,
                           "--login-path", "ci", "--batch-native", "--threads", "2"],
                          capture_output=True, text=True)


for file, old, new in [
    (schema, defaults, ""), (schema, utc, ""), (last, utc, ""), (last, utc, utc * 2),
    (last, "+00:00", "+01:00"), (last, "2024-03-01", "2023-02-29"),
    (last, ".654321", ".65432"), (last, "2024-03-01", "2039-03-01"),
]:
    original = file.read_text()
    file.write_text(original.replace(old, new))
    result = restore()
    assert result.returncode and file.name in result.stderr, result
    assert not sql(target, "SHOW DATABASES LIKE 'bt'")
    file.write_text(original)
result = restore()
assert result.returncode == 0, result
assert snapshot(target) == expected
print("Verified UTC epoch, precision, DDL, defaults, all rows and zero writes on malformed input")

# A valid second batch with a duplicate key is a runtime SQL error. The
# previous chunk remains committed, but neither row of this batch survives.
sql(target, "DROP DATABASE bt")
last.write_text(last.read_text() + prefix + "(1,NULL,NULL,NULL,NULL,NULL);\n")
result = restore()
assert result.returncode and "mysql failed" in result.stderr, result
assert sql(target, "SELECT id FROM bt.z ORDER BY id") == "1\n2\n"
