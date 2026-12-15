# Same-schema stored programs on disposable MySQL 8 instances

Use the separate native `mydumper-programs` binary for either a small integer-key
database or a separate programs-only export alongside multi-column tables. Existing dump, loader, batch, resume,
remap, delta and foreign-key paths keep their existing formats and behavior.
A programs archive cannot be combined with their files.

```sh
cargo build --locked
target/debug/mydumper-programs dump snapshot --database demo --defaults-file /private/source.cnf
target/debug/mydumper-programs restore snapshot --database demo --defaults-file /private/target.cnf
```

Use [connection options](connections.md) and private configuration files.
For direct connections, dump reads `MYDUMPER_USER` and `MYDUMPER_PASSWORD`.
Restore reads `MYLOADER_USER` and `MYLOADER_PASSWORD`. The output directory
must be new. Use only trusted immutable archives and private paths. The
checksum detects corruption. Anyone who can rewrite the archive can
recompute it.

## Programs only with pre-restored tables

**This path does not back up table definitions or rows.** Use a separate,
trusted table backup, keep source tables frozen across both captures, and
restore that backup into a fresh disposable instance before restore-only.
Use a different directory for each archive. For example, if a native table
snapshot already exists and the tables have remained unchanged since then,
the sequence is

```sh
target/debug/mydumper-programs dump-only routines --database demo --defaults-file /private/source.cnf
target/debug/myloader-rs tables --execute --defaults-file /private/target.cnf --batch-native
target/debug/mydumper-programs restore-only routines --database demo --defaults-file /private/target.cnf
```

The ordinary native exporter still rejects a schema containing programs.
For such a source without a matching prior snapshot, an independent
table-only backup is required. Never remove routines to make an export.
The programs-only command scans every table inside one read-only snapshot.
The dedicated `programs-only-v1.sha256` stores the same program tuples and
account as the full profile, with a separate header tag `programs-only-v1`
and a map from each table name to a lookup eligibility flag, SHA-256 of
SHOW CREATE TABLE and SHA-256 of the row stream. The digest covers all
columns in ordinal order, UTC temporal values, exact decimal text and
binary string results. Rows are ordered by the full primary key. Row and
NULL markers and length-prefixed non-NULL fields preserve boundaries.

Restore-only requires the same user schema and exactly the same table set,
definitions (including any AUTO_INCREMENT counter) and logical contents.
It rejects existing routines and events. It compares the full snapshot
before issuing any DDL and rescans after creating the programs. A second
backup with different data, even in a table unused by the routines, fails
preflight. Fingerprints establish content equality, not backup provenance.
The two profiles reject one another's archives.

Up to 64 InnoDB tables are allowed, with no fixed row limit in this mode.
Every table needs an explicit single or composite integer primary key.
Supported visible columns are integers, DECIMAL, VARCHAR, TEXT and BLOB
families, BINARY, VARBINARY, DATE, TIME, DATETIME and TIMESTAMP. Column
names use ASCII letters, digits and underscores. Column extras are limited
to auto_increment or DEFAULT_GENERATED. A table used by the lookup procedure
also needs a signed INT column named `id` and no column named `p`.
Views, generated columns, invisible columns, foreign keys and triggers are
rejected. All other program, identity and privilege restrictions below apply.

## Preconditions

* Use isolated Oracle MySQL 8.0 or 8.4 installations like those in
  [the integration test](../tests/programs.sh). The source must have one
  user schema. Full restore requires an empty target. Restore-only
  requires just the pre-restored schema described above. Keep both isolated from replication
  and concurrent administration. Freeze DDL, privileges, account changes
  and server configuration throughout the operation. Table rows come from
  a repeatable-read consistent snapshot. Catalog reads require the freeze.
  Give restore exclusive access to its disposable target.
* Both servers require event_scheduler OFF or DISABLED, log_bin OFF,
  automatic_sp_privileges OFF, partial_revokes OFF and default_table_encryption
  OFF. The tool changes no global settings. Leave the scheduler disabled.
  An event runs in its definer context if someone later enables it and
  scheduling. The supported routine bodies use invoker security.
* The account must already be the exact DEFINER of every object on the
  source. Both connections must have identical CURRENT_USER(), including
  host (localhost, 127.0.0.1 or %), and no active role. Direct global SELECT,
  EVENT, TRIGGER, REFERENCES and EXECUTE are required for visibility and
  access. Restore also checks CREATE, INSERT and CREATE ROUTINE. Use only
  preconfigured private instances. Matching schema, table, column or
  routine grants are rejected. Accounts and global privileges are outside
  the archive and must be controlled independently. The tool issues no
  grants and never changes a definer.
* DDL commits implicitly. A server failure or verification error can leave
  partial state. Discard that instance and retry with a fresh empty target.

## Accepted grammar

The following fixture illustrates the exact parameter spelling, body
spacing and qualification expected in SHOW CREATE. No DELIMITER processing,
compound statements, dynamic SQL, arbitrary expressions or comments are
supported. Use lowercase ASCII identifiers starting with a letter and
containing only letters, digits and underscores. The same convention applies
to account names. Keep client charset utf8mb4 and connection and schema
collations utf8mb4_0900_ai_ci. Supported stored SQL modes are the standard
MySQL 8 default mode list, STRICT_ALL_TABLES alone or STRICT_TRANS_TABLES alone.

```sql
CREATE DATABASE demo CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci;
USE demo;
SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;
SET time_zone='+00:00';
SET sql_mode='STRICT_ALL_TABLES';
CREATE TABLE items(id INT PRIMARY KEY) ENGINE=InnoDB;
INSERT INTO items VALUES(7);
CREATE FUNCTION fn_scale(p INT) RETURNS INT DETERMINISTIC NO SQL SQL SECURITY INVOKER RETURN p * 3;
CREATE PROCEDURE sp_find(IN p INT) READS SQL DATA SQL SECURITY INVOKER SELECT demo.fn_scale(p) FROM `items` WHERE id = p;
CREATE EVENT ev_daily ON SCHEDULE EVERY 1 DAY STARTS '2025-01-01 00:00:00' ON COMPLETION PRESERVE DISABLE DO DO demo.fn_scale(1);
```

* For full dump and restore, each table must match the canonical SHOW CREATE for the InnoDB table
  above. Up to 64 tables and 10,000 signed INT keys per table are supported.
  Views, triggers and foreign keys are rejected.
* Include 1 to 256 programs. Functions apply +, - or * to p and a canonical
  signed INT literal. Procedures select an included, schema-qualified
  function of p. The entire FROM and WHERE suffix can be omitted. With the
  suffix, a missing key returns no rows. NULL propagates through arithmetic
  and an out-of-range INT return fails under the stored strict mode.
* Events must be DISABLED, never executed, daily, with an explicit UTC
  (+00:00) STARTS in 2001–2037, PRESERVE and no end time. The first DO
  introduces the body. The second discards the result of the included
  function applied to a signed INT literal. The event is never scheduled
  or invoked by the tool. Server-managed timestamps and replication
  origin identifiers are outside the profile.

## Format and verification

For full dump and restore the only file is `programs-v1.sha256` (at most 8 MiB). Its first line is
`mydumper-rs programs-v1 <lowercase SHA-256 of payload>`. The compact JSON
payload is an array of schema, account, sorted table-to-key-array map and
sorted program tuples (stage, name, SQL mode, SHOW CREATE). Stages 1F, 2P
and 3E represent functions, procedures and events. The reader checks
canonical encoding and the entire dependency graph before connecting.
Restore creates the schema, tables and data before functions, procedures
and finally disabled events. It reconstructs each statement from validated
atoms and sends it separately over the native connection. It rereads
definitions, creation context, event state and table data for equality.
Neither command calls a stored program to test it.

Run `bash tests/programs.sh 8.0` and `bash tests/programs.sh 8.4` on Linux
with Docker, Python 3 and the MySQL client after building. Alternatively
set MYSQL_BASE to a matching local MySQL distribution. The test starts
private socket-only servers in separate temporary data directories,
restores a native multi-column fixture with both single and composite keys,
rejects changed schemas, missing tables and altered row values before DDL,
checks metadata, privileges and corrupt archives, then reduces the
disposable target account to SELECT and EXECUTE before opening fresh
sessions to call only the synthetic routines.
