# Restoring an upstream MyDumper export

Run the [interop workflow](../.github/workflows/upstream.yml) on an isolated
Ubuntu 24.04 amd64 runner with Docker. Its installation step verifies the
[upstream 1.0.19-1 Noble package](https://github.com/mydumper/mydumper/releases/tag/v1.0.19-1)
against a pinned SHA-256 before installing it, Oracle's MySQL 8 client and
Expect. With these dependencies and Rust installed, run from the repo root

```sh
cargo build --locked --bin myloader-rs
bash tests/upstream.sh
```

The script needs no database arguments. It creates a random temporary root
password and login path and starts only disposable `mysql:8.0` containers
on random loopback ports. Use a dedicated runner with no untrusted users
or containers. Docker administrators can see container environment values.
The test prints actual tool and server versions, plans, schemas, row counts,
row file digests and expected errors. No dumps are uploaded.

The source is a synthetic utf8mb4 database with three InnoDB tables. The
test runs MyDumper with `-B interop --format=INSERT --hex-blob --rows=1024`,
once plain and once with `--compress=gzip`. It requires multiple numeric
chunks for the 8,192-row integer primary key table. A second table covers
NULL, empty strings and blobs, UTF-8, single and double quotes, backslash,
LF, CRLF and binary bytes including NUL and FF. The third is empty.

Each unmodified directory goes through offline preview and a two-thread
restore on its own fresh instance after the source is removed. The script
compares SHOW CREATE DATABASE, the complete table list, SHOW CREATE TABLE
including indexes, counts and every row ordered by primary key. HEX keeps
byte values unambiguous and distinguishes empty values from SQL NULL.
The test also exercises rejection of malformed copies before any schema
is created and refusal to reuse populated targets.

## Compatibility boundary

Following [upstream output files](https://mydumper.github.io/mydumper/docs/html/files.html),
this test covers database and table schema SQL and numbered INSERT files.
The loader passes trusted SQL to the mysql client verbatim. It does not
parse SQL or restore replication positions. Review SQL before execution.
See the [filename and execution rules](../README.md) for identifier,
dependency, credential and empty-instance requirements.

* `metadata.partial` and unknown files fail the inventory. This includes
  separate views, triggers, post-schema routines, data sidecars and
  two-level chunk numbers.
* Optional `metadata` must be nonempty UTF-8 with lines shorter than 1 MiB
  including line endings. A `Started dump at:` marker requires a subsequent
  `Finished dump at:` with a nonempty value (with or without a leading
  comment marker). Nonzero `is_view`, `is_sequence` and `local-infile`
  flags are rejected. This is a limited check of explicit signals.
* Legacy directories can lack metadata or both markers. Metadata is no
  file manifest. Row counts, checksums, timestamps, session options and
  GTIDs are not validated or applied. Missing chunks, omitted tables,
  truncated SQL and unsupported objects embedded in otherwise accepted SQL
  can escape preview. Verify source and target independently. Other versions,
  LOAD DATA, dependent objects and other compression modes are outside
  this test.
