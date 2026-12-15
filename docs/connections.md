# Connecting to MySQL 8

Use one trusted standalone server per endpoint. Keep DNS, certificates,
configuration and routing stable for the entire run. Readers and locks use
different sessions. Ordinary and batch restore also reconnect for each file.
Do not use a load balancer that can send them to different servers. Restore
only reviewed SQL to an isolated, empty disposable instance with no other
writers. The ordinary preflight can only see databases visible to its account.

Put the connection options together where the original examples use
`--port PORT`, after `--database DB` for export or immediately after
`--execute` for restore. Use separate flag and value arguments.

```sh
mydumper-rs backup --database shop --host db.example.org --port 3306 \
  --ssl-ca /private/ca.pem --rows-per-file 10000
myloader-rs backup --dry-run
myloader-rs backup --execute --socket /run/mysql/restore.sock --login-path restore_demo
```

* TCP needs an explicit port (1–65535). The default host is `127.0.0.1`.
  Only that exact address can omit `--ssl-ca`. In that legacy mode native
  sessions use plaintext and Oracle mysql uses its default negotiation.
  Use a CA even on loopback to require verified encryption.
* Other IPv4 addresses and ASCII DNS names (including `localhost`) require
  `--ssl-ca`. Use a server certificate with the matching IP or DNS SAN.
  Supply `--ssl-cert` and `--ssl-key` together for client authentication.
  Use absolute paths to PEM files and an unencrypted private key. Protect
  keys with filesystem permissions. To enforce mutual TLS on the server,
  use a MySQL account with `REQUIRE X509`.
* Oracle MySQL 8's `mysql` client uses `VERIFY_IDENTITY`. The native mysql
  26 driver uses rustls with certificate and name verification. The CA
  extends its built-in WebPKI roots, so this is **not CA pinning**. Neither
  path retries a failed TLS handshake over plaintext. IPv6 literals,
  verification bypasses and custom TLS modes are unsupported.
* `--socket` requires an absolute Unix socket path and excludes all host,
  port and TLS settings. Protect the socket and its parent directory.
  TCP never switches automatically to a local socket.

## Credentials and configuration

Without a file, export reads `MYDUMPER_USER` and `MYDUMPER_PASSWORD`.
Serial resumable restore reads `MYLOADER_USER` and `MYLOADER_PASSWORD`.
Ordinary and batch restore require `--login-path NAME` after the connection
options and a trusted Oracle MySQL 8 client on PATH. MySQL may also read
default login groups. Dry runs accept no connection options and run offline.

Alternatively use a private UTF-8 file (chmod 600 on Unix), for example
`/private/target.cnf` below. Use separate source and target files.

```ini
[client]
user=restore
password=replace-with-a-private-value
host=restore.example.org
port=3306
ssl-ca=/private/ca.pem
ssl-cert=/private/client.pem
ssl-key=/private/client.key
```

```sh
mydumper-rs backup --database shop --defaults-file /private/source.cnf --rows-per-file 10000
myloader-rs backup --execute --defaults-file /private/target.cnf --batch-native --threads 2
```

For resumable restore, start on a **different empty target** with a new
receipt outside the backup. Retain the same target and receipt for retries.

```sh
myloader-rs backup --execute --defaults-file /private/fresh.cnf --resumable ./receipt
myloader-rs backup --execute --defaults-file /private/fresh.cnf --resume ./receipt
```

The file must contain both credentials. It replaces environment credentials
and excludes login paths. Connection keys may be split between the file
and CLI, with no duplicates. Only the keys above and `socket` are supported.
Use one literal `key=value` per line, no spaces around `=`, no trailing
whitespace, quotes, backslashes, control characters, semicolons, inline
comments or includes. Empty lines and whole lines starting with `#` are
ignored. Values are nonempty, at most 1024 bytes and cannot start with
`--`. Files are limited to 64 KiB. Other sections and options fail closed.

The original file is parsed once. For mysql children the loader writes
only credentials to a temporary private file and redirects login-file lookup
to an absent path in that directory. Use a trusted private temporary
filesystem. Normal exits remove the copy. A forced kill can leave it behind.
Passwords are never command arguments. Ordinary and batch failures after
DDL require a fresh target for retry. All existing snapshot, manifest, lock,
receipt and schema checks still apply.

## Reproduce

With Oracle MySQL 8 server and client binaries on PATH, Python 3 and OpenSSL,
run as an unprivileged user on a host with IPv4 and IPv6 loopback enabled.

```sh
cargo build --locked
python3 -u tests/connections.py
```

This creates temporary data directories, credentials and certificates and
uses random loopback ports. It checks server TLS counters, client certificate
requirements, row fidelity, retries, and rejected connections.
