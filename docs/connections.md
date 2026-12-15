# Connecting to MySQL 8

Use one trusted standalone server per endpoint. Keep DNS, certificates,
configuration and routing stable for the entire run. Readers and locks use
different sessions. Ordinary and batch restore also reconnect for each file.
Do not use a load balancer that can send them to different servers. Restore
only reviewed SQL to an isolated, empty disposable instance with no other
writers. The ordinary preflight can only see databases visible to its account.

Put the connection options together where the original examples use
`--port PORT`, after `--database DB` for export or immediately after
`--execute` for restore. Connection flags accept
both `--key value` and `--key=value`. Keep other arguments in the order shown.

```sh
mydumper-rs backup --database shop --host db.example.org --port 3306 \
  --ssl-mode=VERIFY_IDENTITY --ssl-ca /private/ca.pem --rows-per-file 10000
myloader-rs backup --dry-run
myloader-rs backup --execute --socket /run/mysql/restore.sock --login-path restore_demo
```

* TCP needs an explicit port (1–65535). The default host is `127.0.0.1`.
  Only that exact address can omit `--ssl-ca`. In that legacy mode native
  sessions use plaintext and Oracle mysql uses its default negotiation.
  Any CA implies `VERIFY_IDENTITY`, including on loopback. An explicit
  `--ssl-mode=VERIFY_IDENTITY` always requires a CA. Values are ASCII
  case insensitive. Reject `DISABLED`, `PREFERRED`, `REQUIRED`, `VERIFY_CA`
  and unknown values everywhere, even with a CA. This restricted subset of
  [MySQL connection options](https://dev.mysql.com/doc/refman/8.4/en/connection-options.html)
  never falls back to a weaker mode on a verification failure.
* Other IPv4 addresses and ASCII DNS names (including `localhost`) require
  `--ssl-ca`. Use a server certificate with the matching IP or DNS SAN.
  Supply `--ssl-cert` and `--ssl-key` together for client authentication.
  Use absolute paths to PEM files and an unencrypted private key. Protect
  keys with filesystem permissions. To enforce mutual TLS on the server,
  use a MySQL account with `REQUIRE X509`.
* `--socket` requires an absolute Unix socket path and excludes all host,
  port and TLS settings. Protect the socket and its parent directory.
  TCP never switches automatically to a local socket.

## Which CAs are trusted?

* Export readers, lock owner, watchdog, long-query observer, `--resumable`
  and `--resume` use mysql 26.0.1 with rustls. Upstream adds public WebPKI
  roots to the configured CA file. This repository replaces that built-in
  table with an [empty slice](../crates/no-default-roots/src/lib.rs).
  Only the supplied anchors are loaded. **Upgrade impact** — a chain
  previously accepted via an unrelated public root now fails. Build from
  the repository root with `--locked`. A compile-time assertion rejects a
  nonempty table. CI checks the driver's dependency, too. Review the driver's
  root loading code before changing the exact version or enabling new features.
* Ordinary and batch restore use Oracle MySQL 8 `mysql` for preflight
  and streams with explicit `--ssl-mode=VERIFY_IDENTITY --ssl-ca=...`.
  Use a trusted, unmodified client and login file. The tool delegates
  verification to that client. It cannot enforce the behavior of arbitrary
  executables on PATH. OpenSSL and rustls may differ on chain building
  and name matching, particularly for CN-only certificates. Require a
  matching SAN in your deployment and test both clients.
* Each listed CA can issue other valid certificates for the same name.
  There is no leaf or public-key pinning or configured revocation check.
  Use a narrow PEM root bundle. For rotation, explicitly include both
  roots during transition and remove retired roots between runs.
  Keep the files immutable during a run because sessions reopen them.
  An initial verification failure precedes target writes. Later failures
  cannot undo earlier committed files.
* The separate [database remap](remap.md) command remains loopback-only
  and does not accept this connection block.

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
ssl-mode=VERIFY_IDENTITY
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
and CLI. Neither source overrides the other. Any duplicate, even with
the same value, fails regardless of argument order. Only the keys above and `socket` are supported.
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

## Managed MySQL examples (documentation only)

These are direct TCP connection templates for a source. Substitute the actual
port, exact DNS SAN and verified provider CA file. Use a private credentials-only
`[client]` file. Confirm engine compatibility, grants, snapshot requirements
and routing separately. No cloud service, proxy, connector, IAM token flow or
failover was tested. Never weaken verification to make an endpoint work.

```sh
mydumper-rs rds-out --database shop --defaults-file /private/user.cnf \
  --host "$RDS_INSTANCE_ENDPOINT" --port 3306 --ssl-mode=VERIFY_IDENTITY \
  --ssl-ca /private/rds-roots.pem --rows-per-file 10000
mydumper-rs aurora-out --database shop --defaults-file /private/user.cnf \
  --host "$AURORA_INSTANCE_ENDPOINT" --port 3306 --ssl-mode=VERIFY_IDENTITY \
  --ssl-ca /private/aurora-roots.pem --rows-per-file 10000
mydumper-rs cloudsql-out --database shop --defaults-file /private/user.cnf \
  --host "$CLOUD_SQL_DNS_NAME" --port 3306 --ssl-mode=VERIFY_IDENTITY \
  --ssl-ca /private/cloudsql-roots.pem --ssl-cert /private/client.pem \
  --ssl-key /private/client.key --rows-per-file 10000
```

* [RDS for MySQL](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/USER_ConnectToInstanceSSL.CLI.html)
  — use the instance endpoint and current applicable
  [RDS roots](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/UsingWithRDS.SSL.html).
  A DNS alias or resolved IP might not match the certificate.
* [Aurora MySQL](https://docs.aws.amazon.com/AmazonRDS/latest/AuroraUserGuide/AuroraMySQL.Security.html)
  — choose a single instance whose name matches the certificate. Avoid a
  reader endpoint that can distribute sessions across replicas. Abort
  and reassess the snapshot after topology changes.
* [Cloud SQL for MySQL](https://cloud.google.com/sql/docs/mysql/configure-ssl-instance)
  — for shared CA, resolve the instance DNS name from the server SAN.
  With a customer-managed CA, a configured custom SAN can also work.
  If only an IP without a matching SAN is available, skip direct access.
  Include the client pair when required. A client certificate alone
  does not verify server identity.

## Reproduce

With Oracle MySQL 8 server and client binaries on PATH, Python 3 and OpenSSL,
run as an unprivileged user on a host with IPv4 and IPv6 loopback enabled.

```sh
cargo build --locked
python3 -u tests/connections.py
```

This creates temporary data directories, credentials and certificates and
uses random loopback ports. It checks server TLS counters, client certificate
requirements, row fidelity and retries. It compares write counters, schemas,
ledger and receipt state on rejected connections. A second synthetic CA signs
the same localhost key and SAN. Setting `SSL_CERT_FILE` to that issuer cannot
rescue an unrelated explicit CA. The second root alone and the combined
bundle both work. This exercises local issuers, expiry and unavailable TLS
without changing system trust or DNS. Public roots are excluded from the
native build by construction, without contacting publicly signed servers.
