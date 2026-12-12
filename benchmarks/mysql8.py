"""Release round trips against two private, short-lived MySQL 8 processes."""
import argparse
import filecmp
import os
from pathlib import Path
import platform
import secrets
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from contextlib import contextmanager

BIN = Path("target/release").resolve()
MAC = platform.system() == "Darwin"


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def sql(port, query, output=subprocess.PIPE):
    return subprocess.run([
        "mysql", "--no-defaults", "--login-path=bench", "--protocol=TCP",
        "-h127.0.0.1", f"-P{port}", "--skip-reconnect", "--quick", "-BN",
        "--default-character-set=utf8mb4", "-e", query,
    ], stdout=output, check=True).stdout


@contextmanager
def server(directory, daemon, password):
    directory.mkdir()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    args = [daemon, "--no-defaults", f"--datadir={directory}", "--mysqlx=OFF",
            "--secure-file-priv=NULL", "--skip-log-bin", "--bind-address=127.0.0.1", f"--port={port}",
            "--socket=bench.sock", "--pid-file=bench.pid",
            "--innodb-flush-log-at-trx-commit=2"]
    # Use the package's shared data even with a locally unpacked server.
    if not MAC:
        args.append("--basedir=/usr")
    subprocess.run([*args, "--initialize-insecure"], cwd=directory, check=True)
    init = directory / "init.sql"
    init.write_text(f"ALTER USER 'root'@'localhost' IDENTIFIED BY '{password}';\n")
    proc = subprocess.Popen([*args, f"--init-file={init}"], cwd=directory)
    try:
        for _ in range(180):
            require(proc.poll() is None, "mysqld exited")
            if (directory / "bench.pid").exists() and (directory / "bench.sock").exists():
                try:
                    info = sql(port, "SELECT VERSION(), @@datadir").decode().strip()
                except subprocess.CalledProcessError:
                    time.sleep(0.5)
                    continue
                version, datadir = info.split("\t")
                require(version.startswith("8.0.") and directory.samefile(datadir),
                        "unexpected server identity")
                init.unlink()
                print("MySQL", version, flush=True)
                yield port
                return
            time.sleep(0.5)
        raise TimeoutError("mysqld startup")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def snapshot(port, rows, path):
    require(sql(port, "SELECT COUNT(*) FROM bench.samples") == f"{rows}\n".encode(),
            "unexpected row count")
    with path.open("wb") as out:
        sql(port, """SHOW CREATE DATABASE bench;
            SHOW TABLES FROM bench;
            SHOW CREATE TABLE bench.samples;
            SELECT id, amount, HEX(label), HEX(payload) FROM bench.samples ORDER BY id""", out)


def measure(command, rows):
    flags = ["-l"] if MAC else ["-f", "%M"]
    start = time.monotonic()
    result = subprocess.run(["/usr/bin/time", *flags, *command],
                            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    seconds = time.monotonic() - start
    require(result.returncode == 0, result.stderr)
    if MAC:
        rss = next(int(line.split()[0]) / 1024 for line in result.stderr.splitlines()
                   if "maximum resident set size" in line)
    else:
        rss = int(result.stderr.splitlines()[-1])
    return f"{seconds:.3f} {rows / seconds:.0f} {rss:.0f}"


def benchmark(work, source, target, rows, repeats):
    sql(source, f"""CREATE DATABASE bench CHARACTER SET utf8mb4;
        CREATE TABLE bench.samples (
          id BIGINT UNSIGNED PRIMARY KEY, amount DECIMAL(12,2) NOT NULL,
          label VARCHAR(32), payload VARBINARY(384) NOT NULL
        ) ENGINE=InnoDB;
        SET SESSION cte_max_recursion_depth={rows};
        INSERT INTO bench.samples WITH RECURSIVE seq(n) AS
          (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<{rows})
          SELECT n, -n/100, IF(n%7=0,NULL,CONCAT('茶',n)),
                 REPEAT(UNHEX(SHA2(CONCAT('seed42:',n),256)),12) FROM seq""")
    snapshot(source, rows, work / "expected")
    print("trial readers rows bytes dump_s dump_rows/s dump_KiB load_s load_rows/s load_KiB")
    dump = work / "dump"
    for trial in range(repeats):
        for readers in ((1, 2) if trial % 2 == 0 else (2, 1)):
            extra = [] if readers == 1 else [
                "--threads", "2", "--allow-global-read-lock", "--split-primary-key"]
            export = measure([BIN / "mydumper-rs", dump, "--database", "bench",
                              "--port", str(source), "--rows-per-file", "10000", *extra], rows)
            require((dump / "bench.samples.100000.native.sql").exists() == (readers == 2),
                    "unexpected primary-key split")
            size = sum(p.stat().st_size for p in dump.iterdir() if p.is_file())
            restore = measure([BIN / "myloader-rs", dump, "--execute", "--port", str(target),
                               "--login-path", "bench"], rows)
            snapshot(target, rows, work / "actual")
            require(filecmp.cmp(work / "expected", work / "actual", shallow=False),
                    "DDL or ordered row mismatch")
            print(trial + 1, readers, rows, size, export, restore, flush=True)
            sql(target, "DROP DATABASE bench")
            shutil.rmtree(dump)


def terminate(signum, frame):
    raise SystemExit(128 + signum)


def main():
    signal.signal(signal.SIGTERM, terminate)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rows", type=int, default=100000)
    parser.add_argument("--repeats", type=int, default=2)
    args = parser.parse_args()
    require(2 <= args.rows <= 1000000 and 1 <= args.repeats <= 10, "invalid scale")
    print(platform.platform(), os.cpu_count(), "logical CPUs")
    subprocess.run(["sysctl", "machdep.cpu.brand_string", "hw.memsize"] if MAC else ["lscpu"],
                   check=True)
    if not MAC:
        subprocess.run(["free", "-h"], check=True)
    subprocess.run(["mysql", "--version"], check=True)
    with tempfile.TemporaryDirectory(dir=BIN.parent) as tmp:
        work = Path(tmp)
        os.environ.update(HOME=tmp, MYSQL_TEST_LOGIN_FILE=str(work / ".mylogin.cnf"))
        os.environ.pop("MYSQL_PWD", None)
        password = secrets.token_hex(24)
        subprocess.run(["mysql_config_editor", "set", "--login-path=bench",
                        "--user=root", "--password"], input=password + "\n",
                       text=True, start_new_session=True, check=True)
        daemon = shutil.which("mysqld") or "/usr/sbin/mysqld"
        with server(work / "source", daemon, password) as source, \
                server(work / "target", daemon, password) as target:
            os.environ.update(MYDUMPER_USER="root", MYDUMPER_PASSWORD=password)
            benchmark(work, source, target, args.rows, args.repeats)


if __name__ == "__main__":
    main()
