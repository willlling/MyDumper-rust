"""Disposable loopback Docker integration for native snapshot positions."""
import configparser
import os
from pathlib import Path
import secrets
import subprocess as sp
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from threading import Event


version = sys.argv[1]
status = {"8.0": "SHOW MASTER STATUS", "8.4": "SHOW BINARY LOG STATUS"}[version]
network = "snap-" + secrets.token_hex(8)
password = secrets.token_hex(16)
account = "snap" + secrets.token_hex(8)
containers = []
dump = Path("target/debug/mydumper-rs")
load = Path("target/debug/myloader-rs")
delta = Path("target/debug/mydumper-delta")


def run(*args, stdin=None, timeout=60):
    return sp.run(args, input=stdin, text=True, stdout=sp.PIPE,
                  check=True, timeout=timeout).stdout.strip()


def sql(port, query):
    return run("mysql", "--no-defaults", "--login-path=snapshot", "--protocol=TCP",
               "-h127.0.0.1", "-P" + port, "-BNr", stdin=query, timeout=10)


def start(number):
    # Use fresh datadirs, no image sample users or bootstrap binlog events.
    name = network + "-" + str(number)
    options = ["--skip-log-bin"] if number == 3 else [
        "--log-bin=snap", "--gtid-mode=ON", "--enforce-gtid-consistency=ON",
        "--replica-parallel-workers=1", "--server-id=" + str(number)]
    script = """
        set -e
        mysqld --no-defaults --datadir=/tmp/db --secure-file-priv=NULL --initialize-insecure
        exec mysqld --no-defaults --datadir=/tmp/db --socket=/tmp/s.sock \
            --pid-file=/tmp/s.pid --mysqlx=OFF --secure-file-priv=NULL "$@"
    """
    cid = run("docker", "run", "-d", "--user=mysql", "--network", network,
              "--name", name, "-p", "127.0.0.1::3306", "--entrypoint", "bash",
              "mysql:" + version, "-c", script, "server", *options)
    containers.append(cid)
    port = run("docker", "port", cid, "3306/tcp").split(":")[-1]
    assert port.isdigit()
    for _ in range(90):
        if not sp.call(["docker", "exec", cid, "mysql", "--no-defaults", "-uroot",
                        "-S/tmp/s.sock", "-e", "SELECT 1"], stdout=sp.DEVNULL,
                       stderr=sp.DEVNULL):
            break
        time.sleep(1)
    else:
        sp.run(["docker", "logs", cid], check=False)
        raise RuntimeError("startup failed")
    run("docker", "exec", "-i", cid, "mysql", "--no-defaults", "-uroot",
        "-S/tmp/s.sock", stdin=f"""
        SET sql_log_bin=0;
        CREATE USER '{account}'@'%';
        GRANT ALL ON *.* TO '{account}'@'%' WITH GRANT OPTION;
        CREATE USER 'limited'@'%';
        GRANT SELECT, TRIGGER, EVENT, RELOAD ON *.* TO 'limited'@'%';
        CREATE USER 'feed'@'%' IDENTIFIED BY '{password}';
        GRANT REPLICATION SLAVE ON *.* TO 'feed'@'%';
        """)
    assert sql(port, "SELECT @@hostname") == cid[:12]
    actual = sql(port, "SELECT VERSION()")
    assert actual.startswith(version + ".")
    print("private server", number, actual)
    return port


def export(port, name, mode="local", codec=None, fail=False, user=account, lock=True):
    folder = work / name
    args = [dump, folder, "--database", "shop", "--port", port, "--rows-per-file", "500"]
    if codec:
        args += ["--compress", codec]
    if lock:
        args += ["--threads", "2", "--allow-global-read-lock", "--split-primary-key"]
    if mode:
        args += ["--snapshot-position", mode]
    result = sp.run(args, text=True, capture_output=True, timeout=30,
                    env=dict(os.environ, MYDUMPER_USER=user, MYDUMPER_PASSWORD=""))
    assert password not in result.stderr and "limited" not in result.stderr
    if fail:
        assert result.returncode != 0
        if not lock:
            assert not folder.exists()
            return
        assert (folder / "dump.partial").exists()
        assert not (folder / "mydumper-rs.manifest").exists()
        assert sp.call([load, folder, "--dry-run"], stderr=sp.DEVNULL) != 0
        # A successful write proves that even a failed capture released FTWRL.
        sql(port, "SET sql_log_bin=0; CREATE DATABASE probe; DROP DATABASE probe")
        print("rejected", name, "and released lock")
        return
    assert result.returncode == 0, result.stderr
    run(load, folder, "--dry-run")
    if not mode:
        assert not (folder / "metadata").exists()
        return
    text = (folder / "metadata").read_text()
    assert not any(v in text for v in [password, network, account, "feed@", "SOURCE_USER", "HOST ="])
    config = configparser.ConfigParser()
    config.read_string(text)
    return config


def location(section):
    return section["source_log_file"].strip('"'), int(section["source_log_pos"])


def observe(src):
    file, offset, *_ = sql(src, status).split("\t")
    return file, int(offset), sql(src, "SELECT @@GLOBAL.gtid_executed")


def exercise():
    src, replica, dst = map(start, [1, 2, 3])
    setup = """CREATE DATABASE shop;
        CREATE TABLE shop.marker(id INT PRIMARY KEY);
        CREATE TABLE shop.mirror(id INT PRIMARY KEY);"""
    sql(src, setup)
    sql(dst, setup)
    export(dst, "no-binlog", fail=True)
    sql(dst, "DROP DATABASE shop")
    export(src, "no-lock", fail=True, lock=False)
    export(src, "no-grant", fail=True, user="limited")
    export(src, "no-channel", "replica", fail=True)
    export(src, "base", mode=None, user="limited")

    # Only this session sequence commits on src. Each observation belongs to
    # exactly one marker, even if the dump freezes commits during observation.
    seen = {}
    stop = Event()

    def writer():
        i = 0
        while not stop.is_set():
            i += 1
            sql(src, f"BEGIN; INSERT INTO shop.marker VALUES ({i});"
                     f" INSERT INTO shop.mirror VALUES ({i}); COMMIT")
            seen[i] = observe(src)

    with ThreadPoolExecutor(1) as pool:
        task = pool.submit(writer)
        try:
            for _ in range(200):
                if len(seen) >= 3 or task.done():
                    break
                time.sleep(.05)
            assert len(seen) >= 3
            meta = export(src, "next", codec="gzip")["source"]
            before = len(seen)
            for _ in range(200):
                if len(seen) > before + 1:
                    break
                time.sleep(.05)
        finally:
            stop.set()
            task.result()
    run(delta, "pack", work / "base", work / "next", work / "delta")
    restored = work / "restored"
    run(delta, "materialize", work / "base", work / "delta", restored)
    run("diff", "-r", work / "next", restored)
    run(load, restored, "--execute", "--port", dst, "--login-path", "snapshot")
    ids = sql(dst, "SELECT id FROM shop.marker ORDER BY id")
    assert ids == sql(dst, "SELECT id FROM shop.mirror ORDER BY id")
    n = len(ids.splitlines())
    assert 3 <= n < len(seen) and list(map(int, ids.splitlines())) == list(range(1, n + 1))
    assert seen[n] == (*location(meta), meta["executed_gtid_set"].strip('"'))
    file, offset, _ = seen[n]
    event = sql(src, f"SHOW BINLOG EVENTS IN '{file}' FROM {offset} LIMIT 1")
    assert event.split("\t")[2] == "Gtid" and seen[n+1][2] != seen[n][2]
    print("gzip delta restored exact prefix", n, "of", len(seen), "at", seen[n])

    # Only the test harness configures this disposable replica.
    change = (f"CHANGE REPLICATION SOURCE TO SOURCE_HOST='{network}-1', "
              f"SOURCE_USER='feed', SOURCE_PASSWORD='{password}', "
              "GET_SOURCE_PUBLIC_KEY=1, SOURCE_AUTO_POSITION=1")
    sql(replica, change + "; START REPLICA")
    file, offset, gtids = observe(src)
    assert sql(replica, f"SELECT WAIT_FOR_EXECUTED_GTID_SET('{gtids}', 8)") == "0"
    export(replica, "running", "replica", fail=True)
    sql(replica, "STOP REPLICA SQL_THREAD")
    sql(src, "INSERT INTO shop.marker VALUES (999999)")
    later = observe(src)[2]
    for _ in range(100):
        if sql(replica, f"SELECT GTID_SUBSET('{later}', RECEIVED_TRANSACTION_SET) "
               "FROM performance_schema.replication_connection_status") == "1":
            break
        time.sleep(.1)
    else:
        raise RuntimeError("receiver did not advance")
    info = export(replica, "paused", "replica", "zstd")
    assert location(info["replication"]) == (file, offset)
    assert info["source"]["executed_gtid_set"].strip('"') == gtids
    sql(dst, "DROP DATABASE shop")
    run(load, work / "paused", "--execute", "--port", dst, "--login-path", "snapshot")
    assert int(sql(dst, "SELECT MAX(id) FROM shop.marker")) == len(seen)
    print("zstd replica restored applied prefix, excluding received-only marker")
    sql(replica, "SET GLOBAL replica_parallel_workers=4")
    export(replica, "parallel", "replica", fail=True)
    sql(replica, "SET GLOBAL replica_parallel_workers=1")
    sql(replica, change + " FOR CHANNEL 'second'")
    export(replica, "multiple", "replica", fail=True)


with tempfile.TemporaryDirectory() as tmp:
    work = Path(tmp)
    os.environ.update(HOME=tmp, MYSQL_TEST_LOGIN_FILE=str(work / ".mylogin.cnf"))
    os.environ.pop("MYSQL_PWD", None)
    run("mysql_config_editor", "set", "--login-path=snapshot", "--user=" + account)
    run("docker", "network", "create", network)
    try:
        exercise()
    finally:
        for container in containers:
            sp.run(["docker", "rm", "-fv", container], check=False)
        run("docker", "network", "rm", network)
