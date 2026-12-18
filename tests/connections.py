"""Private MySQL 8 integration test. No existing database or credentials used."""
from contextlib import contextmanager
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess as sp
import tempfile
import time

BIN = Path("target/debug").resolve()
SECRET = secrets.token_hex(24)
HOST = "127.0.0.1"
INVENTORY = """SELECT schema_name FROM information_schema.schemata WHERE
schema_name NOT IN ('mysql','sys','information_schema','performance_schema')"""
ROWS = "SELECT id, HEX(v) FROM demo.a ORDER BY id; SELECT * FROM demo.b ORDER BY id"


def certificates():
    for name in ("ca", "wrong", "client", "server"):
        req = ["openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes",
               "-subj", f"/CN={name}", "-keyout", name + ".key"]
        if name in ("ca", "wrong"):
            sp.run(req + ["-x509", "-days", "2", "-addext", "basicConstraints=critical,CA:TRUE",
                          "-out", name + ".pem"], check=True, stderr=sp.PIPE)
        else:
            sp.run(req + ["-out", name + ".req"], check=True, stderr=sp.PIPE)
            ext = "subjectAltName=DNS:localhost\nextendedKeyUsage=serverAuth" if name == "server" else "extendedKeyUsage=clientAuth"
            Path(name + ".ext").write_text("basicConstraints=CA:FALSE\n" + ext + "\n")
            sp.run(["openssl", "x509", "-sha256", "-req", "-in", name + ".req", "-CA", "ca.pem",
                    "-CAkey", "ca.key", "-CAcreateserial", "-days", "2", "-extfile", name + ".ext",
                    "-out", name + ".pem"], check=True, stderr=sp.PIPE)

    # Reuse the same server key and DNS SAN. Only the issuing root changes.
    sp.run(["openssl", "x509", "-sha256", "-req", "-in", "server.req", "-CA", "wrong.pem",
            "-CAkey", "wrong.key", "-CAcreateserial", "-days", "2", "-extfile", "server.ext",
            "-out", "alternate.pem"], check=True, stderr=sp.PIPE)
    Path("bundle.pem").write_bytes(Path("ca.pem").read_bytes() + Path("wrong.pem").read_bytes())
    Path("index").touch()
    Path("serial.txt").write_text("01\n")
    Path("ca.cnf").write_text("[ca]\ndefault_ca=test\n[test]\ndatabase=index\nserial=serial.txt\n"
                              "new_certs_dir=.\ncertificate=ca.pem\nprivate_key=ca.key\n"
                              "default_md=sha256\npolicy=subject\n[subject]\ncommonName=supplied\n")
    sp.run(["openssl", "ca", "-batch", "-config", "ca.cnf", "-in", "server.req", "-notext",
            "-startdate", "200101000000Z", "-enddate", "200102000000Z",
            "-extfile", "server.ext", "-out", "expired.pem"], check=True, stderr=sp.PIPE)


class Instance:
    def __init__(self, name):
        self.data = Path.cwd() / name
        self.sock = self.data / "s"
        self.cnf = Path.cwd() / (name + ".cnf")
        self.cnf.write_text(f"[client]\nuser=root\npassword={SECRET}\nsocket={self.sock}\n")
        self.local = ["--defaults-file", self.cnf]

    def sql(self, query):
        return sp.check_output(["mysql", f"--defaults-file={self.cnf}", "--protocol=SOCKET", "-BN"],
                               input=query, text=True, timeout=10, stderr=sp.PIPE).strip()

    def accepts(self):
        return int(self.sql("SHOW GLOBAL STATUS LIKE 'Ssl_finished_accepts'").split()[1])

    def writes(self):
        return self.sql("SHOW GLOBAL STATUS WHERE Variable_name IN "
                        "('Com_create_db','Com_create_table','Com_insert','Com_update','Com_delete')")

    def tls(self, user="secure", password=SECRET, ca="ca", host="localhost",
            identity=True, mode="VERIFY_IDENTITY", key="client"):
        config = Path.cwd() / secrets.token_hex(6)
        settings = (f"[client]\nuser={user}\npassword={password}\nhost={host}\nport={self.port}\n"
                    f"ssl-ca={Path.cwd()}/{ca}.pem\n")
        if mode:
            settings += f"ssl-mode={mode}\n"
        if identity:
            settings += f"ssl-cert={Path.cwd()}/client.pem\nssl-key={Path.cwd()}/{key}.key\n"
        config.write_text(settings)
        return ["--defaults-file", config]

    @contextmanager
    def start(self, certificate="server"):
        with socket.socket() as sock:
            sock.bind((HOST, 0))
            self.port = sock.getsockname()[1]
        daemon = shutil.which("mysqld") or "/usr/sbin/mysqld"
        args = [daemon, "--no-defaults", f"--datadir={self.data}", "--mysqlx=OFF",
                "--secure-file-priv=NULL", "--skip-log-bin", f"--bind-address={HOST},::1",
                f"--socket={self.sock}", f"--port={self.port}", "--pid-file=test.pid",
                "--log-error=test.log"]
        if not self.data.exists():
            sp.run(args + ["--initialize-insecure"], check=True, timeout=90)
            init = Path.cwd() / "init.sql"
            init.write_text(f"ALTER USER 'root'@'localhost' IDENTIFIED BY '{SECRET}';\n"
                            f"CREATE USER 'secure'@'%' IDENTIFIED BY '{SECRET}' REQUIRE X509;\n"
                            "GRANT ALL ON *.* TO 'secure'@'%';\n")
            args.append(f"--init-file={init}")
        args += [f"--ssl-ca={Path.cwd()}/ca.pem", f"--ssl-key={Path.cwd()}/server.key",
                 f"--ssl-cert={Path.cwd()}/{certificate}.pem"]
        proc = sp.Popen(args)
        try:
            for _ in range(300):
                if proc.poll() is not None:
                    raise RuntimeError("private mysqld exited")
                if self.sock.exists() and (self.data / "test.pid").exists():
                    try:
                        version, data, port = self.sql("SELECT VERSION(),@@datadir,@@port").split("\t")
                        assert version.startswith("8.") and Path(data).samefile(self.data)
                        assert int(port) == self.port
                        assert int((self.data / "test.pid").read_text()) == proc.pid
                        break
                    except sp.CalledProcessError:
                        pass
                time.sleep(.1)
            else:
                raise TimeoutError("private server startup")
            yield self
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=30)
                except sp.TimeoutExpired:
                    proc.kill()
                    proc.wait()


def run(*args, reject=False):
    p = sp.run(args, text=True, capture_output=True, timeout=40)
    assert SECRET not in p.stdout + p.stderr, "credential in output"
    assert p.returncode == int(reject), (args, p.stdout, p.stderr)


def dump(name, opts, *extra, **kw):
    run(BIN / "mydumper-rs", name, "--database", "demo", *opts, "--rows-per-file", "1", *extra, **kw)


def restore(name, opts, *extra, **kw):
    run(BIN / "myloader-rs", name, "--execute", *opts, *extra, **kw)


def reject_target(t, opts):
    before = t.writes()
    assert before
    for mode in ([], ["--threads", "2"], ["--batch-native"], ["--resumable", "unused"]):
        restore("serial", opts, *mode, reject=True)
        assert t.writes() == before
        assert not t.sql(INVENTORY) and not Path("unused").exists()


def test():
    assert {entry[4][0] for entry in socket.getaddrinfo("localhost", None)} <= {HOST, "::1"}
    certificates()
    target = Instance("target")
    with Instance("source").start() as s, target.start() as t:
        print("Private MySQL", s.sql("SELECT VERSION()"))
        s.sql("CREATE DATABASE demo; CREATE TABLE demo.a(id INT PRIMARY KEY, v VARBINARY(40));"
              "INSERT INTO demo.a VALUES(1,0x00ff),(2,NULL),(3,0x6162);"
              "CREATE TABLE demo.b(id INT PRIMARY KEY); INSERT INTO demo.b VALUES(-3),(42)")
        expected = s.sql(ROWS)
        before = s.accepts()
        dump("serial", s.tls(user="root", identity=False, mode=None))
        assert s.accepts() > before
        before = s.accepts()
        dump("parallel", s.tls(), "--threads", "2", "--allow-global-read-lock", "--split-primary-key",
             "--long-query-guard", "60")
        assert s.accepts() >= before + 5
        dump("local", s.local)
        for bad in (dict(ca="wrong"), dict(host=HOST), dict(password=SECRET+"x"), dict(identity=False),
                    dict(key="server"), dict(mode="VERIFY_CA"), dict(mode="REQUIRED"),
                    dict(mode="PREFERRED"), dict(mode="DISABLED")):
            dump(secrets.token_hex(6), s.tls(**bad), reject=True)
            reject_target(t, t.tls(**bad))
        reject_target(t, t.tls() + ["--ssl-mode=VERIFY_IDENTITY"])
        reject_target(t, t.tls() + ["--port", str(t.port)])
        reject_target(t, t.local + ["--host", HOST])
        print("TLS, mTLS, lock sessions and negative preflights passed")
        for name, mode in (("parallel", []), ("serial", ["--batch-native"]),
                           ("local", ["--resumable", "receipt"])):
            before = t.accepts()
            restore(name, t.tls(), *mode)
            assert t.accepts() > before and t.sql(ROWS) == expected
            restore(name, t.local, reject=True)
            if mode and mode[0] == "--resumable":
                receipt = Path("receipt").read_bytes()
                ledger = "SELECT * FROM _myloader_rs_v1.chunks ORDER BY 1"
                previous = t.sql(ledger)
                writes = t.writes()
                for opts in (t.tls(ca="wrong"), t.tls(host=HOST), t.tls(identity=False)):
                    restore(name, opts, "--resume", "receipt", reject=True)
                    assert t.writes() == writes
                    assert t.sql(ROWS) == expected and t.sql(ledger) == previous
                    assert Path("receipt").read_bytes() == receipt
                for opts in (t.local, t.tls()):
                    restore(name, opts, "--resume", "receipt")
                    assert t.sql(ROWS) == expected
                t.sql("DROP DATABASE _myloader_rs_v1")
            t.sql("DROP DATABASE demo")
            restore(name, t.local, *(["--batch-native"] if mode else []), "--threads", "2")
            assert t.sql(ROWS) == expected
            t.sql("DROP DATABASE demo")
        # Exercise the original credential mechanisms with explicit transport flags.
        sp.run(["mysql_config_editor", "set", "--login-path=test", "--user=secure", "--password"],
               input=SECRET + "\n", text=True, start_new_session=True, check=True, stderr=sp.PIPE)
        flags = ["--ssl-mode=VERIFY_IDENTITY", "--host", "localhost", "--ssl-ca", Path.cwd() / "ca.pem",
                 "--ssl-cert", Path.cwd() / "client.pem", "--ssl-key", Path.cwd() / "client.key"]
        os.environ.update(MYDUMPER_USER="secure", MYDUMPER_PASSWORD=SECRET)
        dump("flags", [*flags, "--port", str(s.port)])
        restore("flags", [*flags, "--port", str(t.port), "--login-path", "test"])
        assert t.sql(ROWS) == expected
        t.sql("DROP DATABASE demo")
        print("Serial, parallel, socket, batch, resume and login-path round trips passed")
    with target.start("alternate") as t:
        # An ambient root must not supplement --ssl-ca in either backend.
        os.environ["SSL_CERT_FILE"] = str(Path.cwd() / "wrong.pem")
        reject_target(t, t.tls())
        for ca in ("wrong", "bundle"):
            restore("serial", t.tls(ca=ca), "--threads", "2")
            assert t.sql(ROWS) == expected
            dump("alternate-" + ca, t.tls(ca=ca))
            dump("untrusted-" + ca, t.tls(), reject=True)
            t.sql("DROP DATABASE demo")
        del os.environ["SSL_CERT_FILE"]
        print("Second issuer accepted only with explicit root or bundle")
    with target.start("expired") as t:
        assert t.sql("SHOW GLOBAL STATUS LIKE 'Ssl_server_not_after'").endswith("2020 GMT")
        reject_target(t, t.tls())
        print("Expired server certificate rejected")
    with target.start("missing") as t:
        assert t.sql("SHOW GLOBAL STATUS LIKE 'Ssl_server_not_after'").strip() == "Ssl_server_not_after"
        opts = t.tls(user="root", identity=False)
        reject_target(t, opts)
        t.sql("CREATE DATABASE demo; CREATE TABLE demo.a(id INT PRIMARY KEY)")
        dump("no-tls", opts, reject=True)
        print("TLS unavailable rejected")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        os.umask(0o077)
        os.chdir(tmp)
        path = os.environ["PATH"]
        os.environ.clear()
        os.environ.update(PATH=path, HOME=tmp, MYSQL_TEST_LOGIN_FILE=tmp + "/.mylogin.cnf", TMPDIR=tmp)
        test()
