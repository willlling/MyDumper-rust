# Stage same-schema row triggers

Use only a trusted, immutable export from an isolated MySQL 8.0 or 8.4
source. Pause DDL, grant and server configuration changes through export.
Use matching server versions and settings and an exclusive, disposable
target with **no user databases**. Keep other writers, replication and
administrators out through verification. The advisory lock only
coordinates cooperating loaders.

With separate private mode-0600 [connection files](connections.md) for
the same existing account, run these commands from the repository root.

```sh
cargo build --locked
target/debug/mydumper-rs backup --database shop --defaults-file /private/source.cnf --rows-per-file 500 --triggers
target/debug/myloader-rs backup --dry-run --triggers
target/debug/myloader-rs backup --execute --defaults-file /private/target.cnf --triggers
```

The flag must be last on both sides. This is a serial, uncompressed
native mode. It excludes foreign keys, views, events, routines, other
engines, explicit snapshot modes, position capture, parallel workers,
batching, remapping, append, resume, delta and mysql-client login paths.
Ordinary export continues to reject databases containing triggers.
Default and parallel readers reject servers with partial revokes enabled
to avoid silently missing objects.

## Supported definitions

* One database with 1–4096 triggers. Database and tables must have the
  standard MySQL 8 SHOW CREATE form for utf8mb4, utf8mb4_0900_ai_ci and
  database encryption off. Use case-preserving names and the native ASCII
  identifier rules. Column names start with a letter or underscore.
  Use simple InnoDB integer columns, optionally unsigned, nullable,
  with integer defaults, AUTO_INCREMENT and an optional single-column
  primary key. Additional indexes, expressions, comments, constraints
  and table options fall outside the accepted DDL grammar.
* BEFORE INSERT or BEFORE UPDATE only. One ASCII assignment of at most
  512 bytes, with spaces as the only whitespace. A term is a NEW column,
  an OLD column on UPDATE, or one to nine decimal digits. The right side
  accepts one term or two joined by one of `+`, `-` or `*`. Column
  names may be backtick quoted and must match catalog case exactly.
  Calls, variables, comments, compound statements, subqueries, dynamic
  SQL and cross-schema references are rejected.
* Each timing/event group is recreated in ascending ACTION_ORDER.
  For example, these two triggers transform 5 to 18. A stored 18 remains
  18 through restore because all historical rows load before either
  trigger is installed.

```sql
CREATE TABLE items (id INT PRIMARY KEY, n BIGINT NOT NULL);
CREATE TRIGGER z BEFORE INSERT ON items FOR EACH ROW SET NEW.n = NEW.n + 1;
CREATE TRIGGER a BEFORE INSERT ON items FOR EACH ROW SET NEW.n = NEW.n * 3;
```

## Identity and recovery

Both sessions must authenticate as the **original DEFINER** of every
trigger. Require an ASCII alphanumeric or underscore user and host
(host may also be `%` or `127.0.0.1`), no partial revokes and direct
global SELECT, UPDATE and TRIGGER. Export also requires EVENT. Restore
requires CREATE and INSERT. When binary logging requires SUPER to
create triggers, the loader refuses without that existing privilege.
These are broad permissions. Use dedicated isolated servers. The tools
never create accounts, grant privileges, change server policy or
substitute a definer. Independently verify account grants and roles on
both servers. They are outside the backup.

The loader checks canonical inventory, SHA-256, table and column
dependencies, trigger order, assignment grammar and native row framing
offline. Each SQL file ends in `.trg.native.sql`. A separate
`triggers.manifest` with header `mydumper-rs triggers-v1 sha256` binds
`triggers.json` and all SQL files. Metadata, manifest and individual
DDL files are each limited to 8 MiB. Reject partial directories,
symlinks and extra files. Hashes detect damage but cannot authenticate
a malicious rewrite. Keep directory contents private and unchanged.

Execution also checks target visibility, emptiness, privileges and exact
SQL_MODE round trips before schema writes. The client charset must be
utf8mb4 with connection collation utf8mb4_0900_ai_ci, utf8mb4_bin or
utf8mb4_unicode_ci. The loader restores each trigger's session settings,
creates it under its explicit definer and compares the resulting catalog
including order, body and creation context. Creation timestamps are new.
DDL and row writes commit independently. **Discard the whole target**
after any failure or interruption, including loss during trigger creation.
Retry only on a fresh empty instance.

## Reproduce

After building, run `python3 -u tests/triggers.py 8.0` and repeat with
`8.4` on Linux with Docker and the mysql client. For local binaries pass
an absolute MySQL bin directory instead of a version. Both paths create
private socket-only servers and synthetic data. Set `OLD_LOADER` to an
older myloader-rs executable to additionally exercise legacy rejection.
