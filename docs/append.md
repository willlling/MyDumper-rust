# Append a native backup to existing tables

Use this opt-in mode only on a trusted, isolated MySQL 8 server over
loopback TCP (127.0.0.1 without TLS). Reserve the target exclusively for
this job. Freeze writes, DDL, grants, replication and scheduled changes.
Take a separate pre-append backup and record the original rows and counters
so you can reconcile an interrupted run. Budget undo, log space and lock
time for **one transaction covering all tables and chunks**.

Supply credentials in a private shell with tracing disabled. Use the same
database and table names on both servers.

```bash
set +x
read -r -p 'Destination user: ' MYLOADER_USER
read -rs -p 'Destination password: ' MYLOADER_PASSWORD
export MYLOADER_USER MYLOADER_PASSWORD
cargo run --locked -- backup --execute --port 3307 --append-native
unset MYLOADER_USER MYLOADER_PASSWORD
```

The argument order above is required. No login path, defaults file, host,
socket, TLS, threads, dry run, remap, deferred foreign keys, batch or receipt
options are accepted. The ordinary restore still checks for an empty instance.

## Preconditions and checks

* Use one trusted, immutable, sealed native dump from this exporter with
  at least one data chunk, plain, gzip or zstd. Obtain it with complete
  visibility of the source objects. SHA-256 detects damage and cannot
  authenticate the producer or establish that hidden objects were absent.
  Snapshot metadata is inert. No replication settings are applied.
* The loader checks the inventory, digests, decompression, restricted
  [native DDL grammar](remap.md#accepted-input), headers, column lists and
  single-row literals before connecting. It checks the streams again during
  loading. No backup DDL or arbitrary session commands are executed.
  MySQL enforces constraints and value ranges during INSERT.
* The target account needs direct global SELECT, REFERENCES, TRIGGER and
  EVENT for catalog visibility and INSERT on every target column. These
  are powerful grants. Use a dedicated account in a controlled environment.
  Role-only visibility, partial revokes and nonempty init_connect fail
  preflight. The loader rejects target database views, triggers (including
  those writing elsewhere), routines, events and incoming or outgoing
  foreign keys. Unrelated base tables and other databases may exist.
* The database and all dumped tables, including empty ones, must already
  exist with matching SHOW CREATE output. Even formatting differences can
  cause rejection. Use ordinary utf8mb4 InnoDB tables with simple keys.
  No generated or invisible columns, expression defaults, checks,
  partitions or custom table options. The only ignored difference is the
  table's next AUTO_INCREMENT value. The source counter is never restored.
* One unpooled connection takes the cooperative `myloader-rs.restore` lock.
  This excludes other participating loaders only. Within the transaction,
  zero-row reads acquire metadata locks on **all** target tables before
  checking definitions and triggers. They remain held through the final
  transaction boundary. The loader uses UTC, strict mode, explicit timestamp
  defaults and NO_AUTO_VALUE_ON_ZERO. Every plain INSERT must affect one
  row without warnings. No replace, ignore, truncate, delete or update occurs.

## Interpret the result before retrying

| Result | Operator action |
| --- | --- |
| Rejected before START TRANSACTION | No append writes were attempted. Fix the input, access or endpoint first. |
| Append rolled back | ROLLBACK was acknowledged. Check counters, resolve the error and verify the original rows before a fresh attempt. A duplicate key anywhere aborts the whole append. |
| COMMIT not sent, rollback unconfirmed | Wait for the session to end and InnoDB rollback to finish. Verify rows and counters before retrying. |
| Append committed | MySQL acknowledged COMMIT. Keep the result and do not repeat the job. |
| Commit outcome unknown, missing final output or process interruption | **Do not retry automatically.** A lost response can mean the entire append committed. Check session termination and compare every target row, including duplicate multiplicities, against the pre-append state and expected union. Retry only after establishing that nothing committed. If uncertain, stop and investigate. |

This mode has no receipt, resume, deduplication or automatic replay.
Even a successful second invocation may duplicate rows on keyless tables.
InnoDB can advance AUTO_INCREMENT on **rollback**. Explicit zero stays zero,
larger IDs can advance the next value and a higher target counter is retained.
Counter changes alone cannot identify a committed transaction.

## Reproduce

Run `cargo build --locked` then `python3 -u tests/append.py` with local
Docker and the MySQL 8 client. Alternatively pass two absolute bin directories
containing unpacked MySQL 8.0 and 8.4 distributions, in that order, with
OpenSSL available. The test starts and removes two private servers. It
round-trips both directions and uses a loopback proxy to interrupt INSERT,
exercise concurrent restore and DDL, and discard an actual COMMIT OK packet.
