# Serial backup of MyISAM, MEMORY and InnoDB tables

Use this mode on small, standalone MySQL 8 databases when blocking writers
is acceptable. Ordinary exports still reject nontransactional tables.

**Before starting**, stop all DDL, grant changes, maintenance and object
creation affecting the database until export exits. Drain application work
that spans engines or databases if business-level consistency matters.
MyISAM and MEMORY changes may already be visible while the InnoDB part of
the same transaction is pending or ultimately rolls back. Locks cannot
repair that state. The dump covers the rows visible while all listed
tables are frozen. It excludes other databases and replication coordinates.

## Run

Use separate private client files (mode 0600) and direct connections to
the intended servers. Follow the [connection rules](../README.md). Keep
the dump directory private and immutable after export.

```sh
mydumper-rs backup --database shop --defaults-file /private/source.cnf \
  --rows-per-file 1000 --compress zstd --lock-tables-ddl-frozen 20
myloader-rs backup --restore-locked-exclusive
myloader-rs backup --execute --defaults-file /private/target.cnf --restore-locked-exclusive
```

The first command acknowledges the freeze and allows 20 seconds total
for acquiring, holding and releasing the locks. Choose 1–60 seconds. Omit
compression for plain SQL or use gzip. The second command verifies files
offline. The last command acknowledges a trusted dump and a disposable,
exclusive, empty target. Prevent concurrent access and keep applications
offline throughout restore.

* Use matching MySQL versions, `lower_case_table_names=0`, no partial
  revokes and direct global SELECT and REFERENCES on both sides. Source
  also requires direct global TRIGGER and EVENT, LOCK TABLES for the
  database, and enabled Performance Schema lock instrumentation. These
  broad grants are for dedicated test accounts. The watchdog uses the same
  account and server as its reader. Avoid proxies and connection pooling.
* Use one nonempty database of ordinary unpartitioned base tables with the
  native identifier and type restrictions. Empty tables are supported.
  Exclude views, triggers, routines, events and foreign keys including
  incoming references. Do not combine this mode with parallel readers,
  a transaction snapshot, position capture, guard options or foreign keys.
* Freeze target grants and keep the same direct account throughout restore.
  Before creating the database, the loader checks CREATE and, if there are
  data chunks, INSERT. Each can be granted globally or on the exact target
  database. For example, grant CREATE and INSERT on `shop.*` in addition
  to the global visibility grants above. For names containing underscores,
  escape them in the grant (for example, `pay\_roll`) to avoid granting
  access to similarly named databases. The loader accepts the matching
  literal or underscore-escaped spelling, but refuses to infer database
  privileges from roles, table grants, broader patterns or overlapping
  matching database grants. A failed privilege check leaves the target
  untouched. Later failures can still leave partial writes.
* Use the same engine support, defaults and SQL settings. Disable automatic invisible
  primary key generation. Allow enough MEMORY capacity including indexes
  and row overhead under `max_heap_table_size`. No automatic engine
  substitution is allowed. Check the restored schema and data before use.
  MEMORY loses its rows on restart.

## Lock and failure boundaries

The exporter enumerates all tables and acquires one `LOCK TABLES` with
strict `READ` for each fully qualified name. It never requests READ LOCAL
or a global read lock. With autocommit off and InnoDB table locks enabled,
it checks the granted metadata locks and InnoDB shared table locks against
the discovered inventory before and after reading. The same session reads
the schema and all rows, using FOR SHARE for current InnoDB reads and
direct SELECT for MyISAM and MEMORY. A changed inventory, unsupported object,
missing lock evidence or read error fails the export.

Server metadata and InnoDB lock waits are limited to three seconds each.
An independent watchdog checks a random session-owned named lock before
disconnecting only the export connection on deadline. The owner attempts
UNLOCK TABLES even on errors and disconnects before sealing. Interrupts,
network loss and server stalls can delay actual release until MySQL
processes the disconnect or its own timeouts. Check server lock state
before retrying. Discard directories with `dump.partial`.

The native v1 SHA-256 manifest covers the dedicated `.locked.native.sql`
names and file bytes, including compressed streams. Older readers reject
these names. Never strip suffixes, edit files or bypass validation.
Checksums provide integrity only. A malicious dump can execute arbitrary
SQL. Restore is serial, with no append, remap, batch, resume or parallel
mode. **On any failure discard the target and start again on an empty
instance.** DDL and prior inserts may persist, and nontransactional
changes cannot be rolled back.

## Reproduce

After `cargo build --locked`, run `python3 -u tests/locked.py` with
matching mysqld and mysql on PATH and a case-sensitive TMPDIR. Linux CI
uses `--docker 8.0` and `--docker 8.4` with a private socket, no network
and synthetic data. Separate source and target instances exercise minimal
grants and verify zero user databases and tables after each rejected
permission check through an independent administrator connection.
Tests inspect the server statement log, stage writers
and an uncommitted transaction, inject output failure, process death and
timeouts, check schema and every row across all codecs, then force a
partial restore by exhausting MEMORY capacity.
