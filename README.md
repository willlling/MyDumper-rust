# MyDumper-rust

[简体中文](./README.zh-CN.md) | **English**

`myloader-rs` is an independent Rust loader for a small subset of
MyDumper directory backups. The filename conventions and phase ordering come
from the [MyDumper project's Restore Stages documentation](https://mydumper.github.io/mydumper/docs/html/restore_stages.html).
This unofficial implementation covers a subset of MyLoader stages.
## Choose a backup and restore mode

Use matching MySQL 8 versions and a trusted, immutable dump. Ordinary
restore needs a fresh, exclusive instance. Choose one mode per backup.

| Need | Mode and limits |
| --- | --- |
| Foreign keys, dependent views and row triggers together | [`--objects`](docs/objects.md) on both sides. Serial InnoDB integer tables, including composite and cyclic keys. Load and verify historical rows before installing triggers. |
| Individual staged formats | [`--foreign-keys`](docs/foreign-keys.md), [`--views`](docs/views.md) (includes optional foreign keys), or uncompressed [`--triggers`](docs/triggers.md). Use the same single flag on both sides. |
| MyISAM or MEMORY alongside InnoDB | [`--lock-tables-ddl-frozen SECONDS`](docs/locked.md) blocks writers for a serial export. Freeze DDL and grants. Use `--restore-locked-exclusive` on an empty target. No foreign keys, views, triggers, routines or events. |
| Restricted routines and events | Separate [`mydumper-programs`](docs/programs.md) archives. Full or programs-only with verified preloaded tables. Requires original definers, scheduler and binlog off. Excludes foreign keys, views and triggers. |
| Faster ordinary native load | [`--batch-native`](docs/batch-native.md) groups adjacent inserts. Each batch commits independently. Discard the target on failure. |
| Resume native InnoDB chunks | [`--resumable` then `--resume`](#resume-native-innodb-data-chunks) with the same receipt and exclusive target. DDL cannot resume. |
| New schema on a populated instance | [`-B`](docs/remap.md) with an unused name. Restricted native DDL, loopback TCP only. |
| Append to matching existing InnoDB tables | [`--append-native`](docs/append.md) uses one transaction on exclusive loopback TCP. Never replay an unknown commit. |
| Replace named InnoDB tables | [`--replace-tables`](docs/swap.md) requires a private socket-only instance, explicit target identity and unused staging and retention names. Verify any uncertain rename before further action. |

### Connections and credentials

See [connection options](docs/connections.md). Only `127.0.0.1` can omit
the CA on TCP. A CA implies `--ssl-mode=VERIFY_IDENTITY`. Other TLS modes
are rejected. Native TLS trusts only supplied roots. Use a matching SAN
and supply client cert and key together for mutual TLS. An absolute
`--socket` excludes host, port and TLS options.

* Export uses `MYDUMPER_USER` and `MYDUMPER_PASSWORD`. Native restore
  (resume, triggers, objects and programs) uses `MYLOADER_USER` and
  `MYLOADER_PASSWORD`. Remap, append and swap require these target variables.
* Ordinary, batch, foreign-key, view and locked restores use Oracle MySQL 8
  `mysql` with `--login-path NAME` or a private `--defaults-file FILE`.
  A mode-0600 `[client]` file with user and password can also replace
  environment credentials except for remap, append and swap. Keep source
  and target files separate. Never repeat a connection key.

## Export one database with mydumper-rs

For [combined objects](docs/objects.md), use separate private files with
endpoints and the original definer account. Freeze DDL and grants. The
offline check validates files and dependencies. MySQL checks for orphan
rows when constraints are added. Discard a failed target, including any
committed DDL and rows.

```sh
cargo build --locked
target/debug/mydumper-rs combined --database shop --defaults-file /private/source.cnf --rows-per-file 500 --compress zstd --objects
target/debug/myloader-rs combined --dry-run --objects
target/debug/myloader-rs combined --execute --defaults-file /private/target.cnf --objects
```

For ordinary tables, use the following loopback example.

Use a trusted, isolated MySQL 8 source on loopback TCP (no TLS) and a new
output directory under a private, writable parent. Supply MYDUMPER_USER
and MYDUMPER_PASSWORD through the environment, e.g. in Bash with tracing
disabled. The example assumes a disposable source on port 3306.

```bash
set +x
read -r -p 'Source user: ' MYDUMPER_USER
read -rs -p 'Source password: ' MYDUMPER_PASSWORD
export MYDUMPER_USER MYDUMPER_PASSWORD
cargo run --locked --bin mydumper-rs -- backup --database shop --port 3306 --rows-per-file 10000
unset MYDUMPER_USER MYDUMPER_PASSWORD
cargo run --locked -- backup --dry-run
# Only after preparing the empty, separate target described below
cargo run --locked -- backup --execute --port 3307 --login-path restore_demo --threads 2
```

Compression defaults to off. With the source environment set as above,
choose one codec after the positive row limit and before any parallel
options. Only use the parallel example with permission to take the global
read lock described below.

```bash
cargo run --locked --bin mydumper-rs -- backup-gz --database shop --port 3306 --rows-per-file 10000 --compress gzip
cargo run --locked --bin mydumper-rs -- backup-zst --database shop --port 3306 --rows-per-file 10000 --compress zstd --threads 2 --allow-global-read-lock
cargo run --locked -- backup-zst --dry-run
```

Both codecs work with serial export, concurrent tables and
`--split-primary-key`. Each active writer buffers SQL and streams it into
one independent file per schema or chunk. Each file is finalized, flushed
and synced before sealing. Zstd output includes a frame checksum.
The compression choice does not change the restore command.

Use the option order shown and a positive row limit. By default the Rust mysql driver
uses one connection, one read-only REPEATABLE READ transaction with
WITH CONSISTENT SNAPSHOT, and one streaming SELECT per table. InnoDB row
reads share a snapshot across concurrent DML. Freeze DDL and grant changes
throughout. SHOW CREATE, object discovery and AUTO_INCREMENT counters are
outside the row snapshot. For matching counters, pause writers too.
Memory scales with the largest row (including hex expansion), schema
metadata and file count. Each row becomes one INSERT. Keep statements
under client/server packet limits. Chunks replay in source scan order,
which can vary between runs. Empty tables have only DDL.

For [single-session exports with narrower grants](docs/snapshot.md), append
`--no-locks` or `--backup-lock` after optional compression. Both modes
exclude parallel readers. The latter requires BACKUP_ADMIN and allows DML.

Default and parallel exports require direct global SELECT, TRIGGER and EVENT grants
for metadata visibility. Use an isolated test account with no partial
revokes or object filtering. These are broad privileges. Use matching
server versions, case-sensitive schema names and ordinary standalone
InnoDB tables with the ASCII name rules below for databases, tables and
columns. For [staged native foreign key restore](docs/foreign-keys.md),
opt in on both export and restore with `--foreign-keys`. For [same-schema
projection views](docs/views.md), use `--views` on both sides. This mode
also stages any supported foreign keys. By default
views, triggers, events, stored routines, foreign keys, other
engines and unsupported column types are rejected. Native dumps support [explicit INVISIBLE columns and a
subset of VIRTUAL and STORED columns](docs/derived.md). Use matching
MySQL 8 versions and disable automatic invisible primary keys on the
target. Generated expressions are limited to exact arithmetic over signed
integer and DECIMAL inputs. Server accounts,
grants, external tablespaces and other server configuration are outside
the backup. DDL is copied from SHOW CREATE and must be trusted and
portable to the target.

Supported values are NULL, integer types including unsigned, DECIMAL,
[latin1, utf8mb3, gbk](docs/charset.md) and
utf8mb4 CHAR/VARCHAR and TEXT families, BINARY/VARBINARY and BLOB families,
DATE, DATETIME, TIMESTAMP, TIME, [JSON, BIT and YEAR](docs/native-types.md)
and [FLOAT, DOUBLE, ENUM and SET](docs/exact-types.md).
Use finite floating-point values without negative zero or explicit scale.
ENUM uses nonzero ordinals and SET uses bitmaps. Upgrade both tools for
these types. Explicit invisible columns require 8.0.23 or later.
Text and binary values use hex literals. Other types outside the spatial subset below,
other text charsets and unsupported EXTRA attributes
fail the export.

### Spatial columns in trusted native snapshots

The [MySQL 8 native spatial subset](docs/spatial.md) preserves the complete geometry bytes,
SRIDs 0 and 4326, nullable values and spatial indexes. Use ordinary,
batch or resumable restore to an empty instance. Database remapping and
custom spatial reference systems are unsupported.

### Moving temporal data between time zones

Use the same native commands and a fresh directory. File names and manifest
checks are unchanged. Existing dumps remain readable. Re-export failed
backups from the source. Never remove `dump.partial` or edit SQL headers.

Every snapshot reader sets its session to `+00:00` before starting the
transaction. Each temporal table's SHOW CREATE and each of its data chunks
run in UTC on restore, even with separate mysql clients. The table DDL
also explicitly enables `explicit_defaults_for_timestamp` for that session.
No server global or host time zone change is needed. TIMESTAMP preserves
the instant, including constant defaults. Its displayed local date may
change. DATE and DATETIME preserve calendar fields. TIME preserves signed
durations, including hours above 23. Fractional precision 0–6, NULL,
explicit historical values and automatic DEFAULT / ON UPDATE
CURRENT_TIMESTAMP on TIMESTAMP or DATETIME are supported. Future DATETIME
defaults follow the application's session clock.

Use valid Gregorian dates in years 1000–9999, MySQL 8 TIMESTAMP instants
from 1970-01-01 00:00:01 through 2038-01-19 03:14:07 UTC and TIME within
±838:59:59. Zero or incomplete dates, invalid calendar dates and unsupported
default expressions abort export, including invalid defaults on empty tables.
Values already normalized by MySQL before backup cannot be recovered.
Both the streaming loader and [resumable restore](#resume-native-innodb-data-chunks)
support temporal dumps. Consumers that only understand the old one-line session
header must reject these tables until they can apply UTC in every DDL and data session.

The existing MySQL 8 CI job runs `tests/temporal.sh` via `tests/mysql8.sh`.
It compares UTC SHOW CREATE, every row, Unix timestamps, microseconds and
default/update behavior across +09:00 and -07:00 servers in serial and
parallel range modes.

### Opt in to parallel table export

With the same environment as above, use a new directory and append **both**
options in this order. The reader count must be 2–16.

```sh
cargo run --locked --bin mydumper-rs -- parallel-backup --database shop --port 3306 --rows-per-file 10000 --threads 4 --allow-global-read-lock
```

To check for long statements across the instance before requesting the lock,
append [`--long-query-guard 30` and optionally `--long-query-wait 10`](docs/query-guard.md).
This requires a direct global PROCESS grant.
The guard leaves queries running unless you explicitly authorize
[one dedicated, registered read](docs/query-guard.md#cancel-one-registered-read)
with a positive wait and `--kill-long-queries TICKET`. Review the connection reuse race before opting in.

Only use this on a standalone MySQL 8 instance where you can pause writes
**across all databases**. The account also needs RELOAD or the applicable
FLUSH_TABLES privilege for [FLUSH TABLES WITH READ LOCK](https://dev.mysql.com/doc/refman/8.0/en/flush.html).
Long statements can delay acquisition and writes can queue even while it
waits. Keep DDL and grant changes frozen from before startup through exit.
For optional [binlog, GTID and replica coordinates](docs/snapshot-position.md),
append `--snapshot-position local` or see the restricted replica mode there.
The lock covers row snapshot creation and any requested position read, so the same metadata and
AUTO_INCREMENT limitations apply. Never route connections through a proxy
or across replicas.

1. Open N dedicated readers and configure REPEATABLE READ. Open a lock
   owner and a watchdog with the same credentials (N+2 connections peak).
2. Acquire the global read lock. While commits are blocked, start a
   read-only WITH CONSISTENT SNAPSHOT transaction on every reader.
   Require all replies and a successful UNLOCK TABLES on the original
   session. Close both control sessions before discovery or file output.
3. Assign whole tables to readers, streaming one row at a time per reader.
   Memory for rows and buffers scales with N. Print counts in binary table
   name order and seal the same native inventory only after all readers
   finish and commit. Long snapshots can retain InnoDB undo history.

The lock session sets a 3 s metadata lock wait timeout and 6 s idle
timeout. A shared 5 s deadline covers acquisition through unlock. On
failure or expiry the watchdog requests termination of the lock session
using the account's right to kill its own connections. Control sockets
have 5 s timeouts and parallel readers have 30 s connect and I/O timeouts
per operation. These are cancellation bounds, not a hard guarantee of
server cleanup time if MySQL or the host stalls. Check server sessions
before retrying. There is no reconnect or fallback. On error workers
stop taking tables, in-flight streams may drain, and uncommitted
transactions roll back on disconnect. Discard any partial directory.

### Split a table across readers

Append `--split-primary-key` after both parallel options to process tables
in catalog order and use the reader pool **within** each table. For example,

```sh
cargo run --locked --bin mydumper-rs -- range-backup --database shop --port 3306 --rows-per-file 10000 --threads 4 --allow-global-read-lock --split-primary-key
```

The same global write pause, deadlines, grants and N+2 peak apply. Only
after unlock, one existing reader finds MIN and MAX for a single-column
TINYINT, SMALLINT, MEDIUMINT, INT or BIGINT primary key (signed or unsigned).
Up to N adjacent inclusive intervals divide the key span. Readers stream
each interval in ascending key order using their original snapshots.
An empty table gets DDL only. A missing, composite or noninteger primary
key uses one ordinary whole-table scan for otherwise supported tables.

Ranges divide key space, so gaps and skew can leave readers idle. This
mode can cost more on many small tables. Each range starts its own
row-limited files. Numeric suffixes start at range index times 100000
(the existing total SQL file cap), then increment locally. Gaps are
intentional and numeric replay preserves primary key order regardless
of completion order. Changing reader count can change file boundaries.
A failed range aborts the export under the same partial-directory rules.

### Native integrity checks

Ordinary native files use `.native.sql`, `.native.sql.gz` or `.native.sql.zst`.
For example, `shop.items.00000.native.sql.gz` is the first gzip chunk. The exporter exclusively creates the directory and files.
Keep failed output for inspection only and retry with a new path.
`dump.partial` remains until the last step. After commit, the exporter
reads back the files and writes `mydumper-rs.manifest` with a version 1
header by default, SHA-256 and length of the stored bytes (including compression),
and exact filename per SQL file in plan order,
then a completion record with the count. Dry run and execution both
rebuild and compare this inventory before starting any client. Missing
manifests, unexpected entries, mixed formats, incomplete output and
mismatches are rejected.

Checksums detect accidental damage. They cannot authenticate rewritten
files and manifests, detect removal of all native markers followed by
renaming to legacy filenames, or protect against concurrent changes.
Keep the directory private and immutable through restore. Legacy
MyDumper directories have no verifiable inventory.

## Inspect a dump offline

Use stable Rust, Cargo and a C toolchain for the zstd dependency.
Offline planning and Cargo tests do not require MySQL.

```sh
cargo run --locked -- fixtures/shop
cargo run --locked -- fixtures/shop --dry-run
```

Both commands validate the directory and print the same plan without starting
a client. The sample creates one table and supplies three rows in two chunks.

```text
dry run (offline)
metadata present (completeness unverified)
4 SQL files
database shop-schema-create.sql
table    shop.items-schema.sql
data     shop.items.00000.sql
data     shop.items.00001.sql
```

## Accepted directory

Use a finished, immutable, flat directory with at most 100,000 readable,
nonempty, regular SQL files. Entries are processed in the following order.

| Stage | Filename | Expected trusted content |
| --- | --- | --- |
| 1 | `DB-schema-create.sql` | CREATE DATABASE for DB |
| 2 | `DB.TABLE-schema.sql` | CREATE TABLE for TABLE |
| 3 | `DB.TABLE.CHUNK.sql` | self-contained INSERT statements |

Any SQL filename can also end in `.sql.gz` or `.sql.zst` in place of
`.sql`. Mixed formats are allowed. Compression does not distinguish
duplicate steps. Before sealing a native dump and before any restore client
starts, every SQL file is streamed to EOF offline. Dry runs perform the
same checks. Empty output, decoder errors, truncation within a frame and
gzip or zstd signatures in plain files fail preflight. Restore reopens
and decodes files again. This costs additional reads and CPU but requires
no temporary SQL copies. Zstd windows are limited to 128 MiB per decoder.
There is no total decoded size or time limit.

Only restore trusted, immutable input. This check cannot validate SQL
semantics. Legacy archives can lose a whole frame or suffer corruption
without a checksum and still decode successfully.

Within a stage, database and table names sort by ASCII bytes, then chunks
sort numerically (2 before 10). Names use 1–64 ASCII letters, digits or
underscores. System database names and case collisions are rejected.
Chunk numbers are unsigned decimal u64 values. Leading zeroes are accepted,
so 01 and 1 for the same table conflict. Tables require matching database
files and chunks require matching table files. Schema-only dumps are allowed.

For legacy dumps, the optional regular file `metadata` is checked for
unfinished dumps and unsupported flags. See the [upstream MyDumper test
and metadata limits](docs/upstream.md). Missing chunks,
gaps, row counts, SQL syntax, object names inside SQL and dump completeness
are **not verified**. Check them independently. Unknown entries, including
partial metadata, symlinks, subdirectories, subchunks,
unchunked data, LOAD DATA sidecars and separate view, trigger or routine
files, cause an error before execution. Do not rename unsupported files to
bypass validation.

## Execute on a fresh disposable instance only

Use a dedicated, empty, isolated MySQL 8 server with no
concurrent writers. Never target an existing deployment. Review every SQL
file first. SQL runs verbatim with the account's privileges and could select
another database or destroy data. Use an account restricted to the intended
new schema, a trusted PATH and a trusted, unchanged dump directory.

Install Oracle's MySQL 8 `mysql` client and configure a dedicated
[login path](https://dev.mysql.com/doc/refman/8.0/en/option-file-options.html).
The editor prompts interactively and changes your local login file. Verify
the account, path and port before opting in. The example assumes a fresh
test server on port 3307 and an account named restore.

```sh
mysql_config_editor set --login-path=restore_demo --user=restore --password
cargo run --locked -- fixtures/shop --execute --port 3307 --login-path restore_demo
```

For independent tables, append `--threads 4` to the execute command.
The default is 1 and the accepted range is 1–32. Databases and tables
are created serially before any data loads. Each worker sends a single
table's chunks in numeric order before taking another table. Progress
lines can interleave across tables. Use one thread when order matters.
Each active stream needs its own decoder buffers and client connection.

Use the option order shown. Login path names follow the identifier rules
above. The loader passes no password, removes MYSQL_PWD and uses
`--no-defaults` (MySQL still reads login paths, including default groups).
This example forces TCP to 127.0.0.1. All restores using the client disable reconnect and local infile.

Before sending SQL, a read-only query must report zero visible non-system
schemas. This guard cannot detect hidden schemas, a misconfigured login path
or concurrent changes. Isolation is essential. Each file gets a fresh
client process, with the filename's database selected for tables and data.
The loader streams bytes over stdin without a shell or SQL splitting. Plan
memory scales with file count. Client and server statement size limits still
apply. Client output is suppressed to avoid logging sensitive SQL. On failure
check the reported stage/file, exit status, login settings and server logs.

After a worker reports failure, workers stop starting files and wait for
in-flight clients. Earlier changes may persist, including part of the failing
file. Discard the instance and retry on another fresh one.
Ordinary table loading has no rollback, resume, dependency sorting, deferred
indexing, cross-file session state or SQL sandbox.

## Resume native InnoDB data chunks

Use one **trusted, immutable, complete** native v1 or v2 dump from
`mydumper-rs`. Plain `.native.sql`, gzip `.native.sql.gz` and zstd
`.native.sql.zst` use the same commands below. Leave filenames and stored
bytes intact, including for completed chunks. Recompression changes the
manifest binding even when the decoded SQL is identical.
Keep the source offline during restore if desired. Never
splice files from a new export into an old snapshot. An interrupted export
needs a fresh full export. SHA-256 detects changes but cannot establish
provenance. Review the SHOW CREATE statements before executing them.

Start with a fresh, exclusive, standalone MySQL 8 target. Use a private directory outside the dump for a new
receipt. Configure the target account with direct SHOW DATABASES for
inventory visibility (global SELECT also works) and CREATE, SELECT and
INSERT on the dump database and `_myloader_rs_v1`. Escape underscores
in database grant patterns. Avoid partial revokes, filtered metadata,
replication and any other clients that can modify data, grants or DDL.
The advisory lock only coordinates these resumable sessions. Keep the
target isolated even between attempts. Hidden triggers, concurrent changes
and deliberate state forgery are outside the checks.

```bash
set +x
read -r -p 'Target user: ' MYLOADER_USER
read -rs -p 'Target password: ' MYLOADER_PASSWORD
export MYLOADER_USER MYLOADER_PASSWORD
cargo run --locked -- backup-zst --execute --port 3307 --resumable ./restore.receipt
# On interruption during data loading, including an unknown COMMIT outcome
cargo run --locked -- backup-zst --execute --port 3307 --resume ./restore.receipt
unset MYLOADER_USER MYLOADER_PASSWORD
```

* Before connecting, both commands verify the entire inventory against
  the manifest and read every decoded stream to EOF. During setup the
  loader rechecks each DDL stream and its stored SHA-256 before executing
  that statement. A failure here can leave earlier DDL in place.
* Both commands hold a named lock on one Rust driver connection until
  disconnect. Startup requires an empty instance. DDL commits separately.
  Only after all schemas are ready does the loader record a random task
  identifier and binding in ledger row zero and sync the local receipt.
* Resume verifies the receipt, server UUID, exact manifest, database and
  InnoDB table inventory, SHOW CREATE definitions (except the moving
  AUTO_INCREMENT counter), visible triggers, ordered ledger prefix and
  all committed rows. Before appending data or reporting completion, it
  rereads the trusted chunks named by the v1 ledger, checks each chunk's
  row count and scans each target table. JSON columns also require a
  server-side type check per column. Tables without committed
  chunks must be empty. A mismatch stops the run without changing progress.
  Existing v1 receipts work with their matching v1 ledgers and original
  dumps. Verification recomputes contents from those files on each retry.
  Missing or incompatible state is rejected. There is no migration or
  fallback to trusting a count.
* Each row uses the exporter's column order. FLOAT and DOUBLE use the same
  binary read and canonical scientific notation as export. ENUM and SET use
  unsigned ordinals and masks. Other columns retain their wire bytes. NULL
  has its own marker. Non-NULL fields carry lengths and exact bytes after
  hex decoding or removal of temporal quotes. UTC keeps TIMESTAMP instants
  comparable across server zones. DATE, DATETIME and signed TIME retain
  their original calendar or duration values and fractional precision.
* For each table the loader draws a fresh 32-byte salt and compares counts
  and sums of salted SHA-256 row hashes modulo 2^256. Order is irrelevant
  and duplicates contribute repeatedly. This probabilistic check assumes
  fixed inputs and a trusted server. It runs under the session lock before
  the next transaction and adds a linear pass over committed input and
  target rows, including on completed retries. Allow memory for the largest
  target row. This check covers previously committed rows at startup. It
  does not rescan new writes at the end of the same invocation. To verify
  a finished restore, run the same `--resume` command again with the target
  still isolated.
* One transaction contains a chunk's single-row native INSERTs and its
  `_myloader_rs_v1.chunks` entry. The ledger stores sequence, filename,
  SHA-256 and row count. Sequence follows actual plan order, including
  sparse range filenames. The loader hashes stored bytes as it reads,
  decodes one INSERT at a time and checks EOF, frame trailers and the
  digest before writing the ledger entry. A bad tail, input mismatch,
  SQL error (including a duplicate key), warning or unexpected affected
  row count aborts the chunk. Earlier committed chunks remain durable.
* No plaintext staging files are created. Size chunks for transaction
  limits and allow memory for the plan, ledger, decoder, one table
  definition and the largest statement. Each decoded DDL file or INSERT
  line is capped at 1 GiB.
  Driver and server packet limits can be lower. The zstd window limit
  remains 128 MiB. No batching, threads, login paths, legacy files,
  arbitrary data SQL, semicolons inside DDL or incremental restore are
  supported in this mode.
* Keep the ledger and receipt, including after success, until validation
  is complete. No automatic cleanup occurs. A missing or incomplete
  receipt, interrupted DDL, changed input or uncertain target integrity
  requires investigation. Discard the disposable target and restart on a
  fresh instance with a new receipt if readiness cannot be established.
  Never edit progress or reuse a target after removing the ledger.

### UTC temporal files in resumable mode

The streaming reader accepts native DATE, DATETIME, TIME and TIMESTAMP
tables alongside ordinary tables. After the SQL mode line, temporal files
require exactly `SET SESSION time_zone='+00:00';` and temporal schema files
also require `SET SESSION explicit_defaults_for_timestamp=1;` immediately
after it. Ordinary files keep their original header. Each invocation sets
both options on the locked session before DDL, fingerprinting and inserts.
Only TIMESTAMP instants undergo timezone conversion. Keep civil DATETIME
and DATE values and signed TIME durations in their original representation.

Before connecting, the reader checks headers, native row syntax and the
temporal column order, types and precision against canonical SHOW CREATE.
Temporal literals require valid dates and clock ranges, exact fractional
widths (0–6), and UTC TIMESTAMP seconds from 1970-01-01 00:00:01 through
2038-01-19 03:14:07. Fixed temporal defaults and matching CURRENT_TIMESTAMP
defaults or automatic updates are supported. Zero dates, offsets in values
and expressions in rows are rejected. This extra pass reads all chunks,
including committed ones. It cannot predict SQL errors such as duplicate
keys or incompatible server settings. Those retain the DDL and chunk
failure semantics above.

Run `cargo build --locked` then `python3 tests/resume.py` as a non-root
user with MySQL 8 `mysqld` and `mysql` on PATH. The test creates temporary
servers under target. On Linux with restricted host MySQL datadirs, use
the Docker commands in `.github/workflows/resume.yml`. CI runs the server,
relay and clients together as an unprivileged user with loopback only.
Only the two binaries and test script are mounted, all read-only.
The suite repeats for plain, gzip and zstd. It tests truncated streams
with updated manifests, duplicate keys, and changes after preflight,
including extra frames with unchanged SQL. It checks the exact ledger
prefix and verifies rollback before retrying. For temporal tables it
builds independent fixtures and tests defaults, automatic updates and
fractional values across +09:00 and -07:00 servers. CI runs
`MYDUMPER_TEST_TEMPORAL_EXPORT=1 python3 tests/resume.py`
to exercise real parallel exports in the temporal recovery tests.
Malformed header and literal cases still use resealed fixtures.
The relay intercepts MySQL packets to interrupt DDL, a second
chunk, COMMIT before delivery and the server's OK before client receipt.
For the seven-row bag the expected committed chunks/rows are 1/2, 1/2
and 2/4 after the three data failures. Repeated resume yields six ledger
entries across two populated tables, with two NULLs, three hex 61 and two hex 62
in the bag and primary keys 1 and 999999 in the other populated table.
Tests cover duplicate counts, reordering, unrecorded rows, a 1 MiB BLOB,
temporal precisions 0 through 6, a change of server time zone and one
microsecond edits before and after completion. Look for `no writes` lines
for changed values, duplicate counts and the same primary key with a changed
payload. These assertions compare actual rows, progress and Performance
Schema write counters on the disposable instance. The restore account
needs no extra monitoring privileges.

## Check locally

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

The Unix integration tests isolate PATH to a temporary fake mysql executable.
They exercise ordering, input rejection, preflight, streaming and failure
handling. The GitHub Actions MySQL job runs a separate end-to-end test.

On an isolated Ubuntu 24.04 amd64 runner with Docker, the Oracle MySQL 8
client (including mysql_config_editor), gzip, zstd, Python 3 and MyDumper 1.0.19-1
installed as in [the workflow](.github/workflows/check.yml), run

```sh
cargo build --locked
bash tests/mysql8.sh
```

The script starts fresh `mysql:8.0` containers on random loopback ports
with passwordless root for this test only. Use a disposable runner with
no other users or untrusted containers. It compares column definitions,
keys, counts and all six rows across serial, parallel, gzip and zstd runs,
then dumps the verified data with MyDumper 1.0.19-1 (`--format=INSERT`)
and loads that directory unchanged on another server. The sample covers
two simple InnoDB tables, UTF-8, NULL and escapes. It also checks dry runs,
nonempty target refusal and a duplicate key failure. Other upstream versions,
output modes and dependent tables are outside this test.

The native test keeps the verified upstream server as a source and starts
a second empty MySQL 8 container. For plain, gzip, zstd and primary-key
split zstd exports it compares SHOW CREATE and all rows
for four tables including an empty table, exact decimals, unsigned BIGINT
and binary values. It also checks that missing, changed, truncated and
unfinished dumps leave the target schema absent. For both codecs the
test rewrites the manifest hash and length after truncating, corrupting
or replacing the last samples chunk with plain text. Both dry run and
execution must still reject each directory before CREATE DATABASE.

For plain, gzip and zstd, the parallel test uses a synthetic writer advancing three tables in one
transaction. It observes two simultaneous SELECTs via Performance Schema,
checks that a later commit precedes dump completion, then verifies the
shared revision, every key and binary payload, multiple chunks and an
empty table on a separate empty server. It also denies lock privileges,
blocks lock acquisition and kills a streaming reader in separate runs,
checking session cleanup, write progress and rejection of partial output.

The range test checks distinct simultaneous connection IDs and exact
predicates for rows 1–4096 and 4097–8192 of the same table. It kills one
reader in a failure run. A successful run checks changes on both sides of
the split and across tables at one restored revision, all IDs and binary
values, empty and singleton tables, signed and unsigned BIGINT endpoints,
sparse keys and whole-table fallback on a fresh target.

## Select databases and tables

Use `mydumper-rs backup --databases east,west --include-tables east.items,west.items --port 3306 --rows-per-file 10000 --backup-lock` for one InnoDB row snapshot. See [selection, privileges and isolated restore](docs/selection.md).
