# Snapshot coordinates on MySQL 8.0 and 8.4

Use only on a trusted, single MySQL server where you are authorized to
block commits server-wide. Keep DDL, grants, log administration and
replication configuration frozen throughout export. Follow the existing
[InnoDB export restrictions](../README.md#opt-in-to-parallel-table-export).
Use a fresh path and supply MYDUMPER_USER and MYDUMPER_PASSWORD.

```sh
target/debug/mydumper-rs backup --database shop --port 3306 --rows-per-file 10000 \
  --compress zstd --threads 2 --allow-global-read-lock --snapshot-position local
target/debug/myloader-rs backup --dry-run
cat backup/metadata
```

Append the option last, after any `--split-primary-key`. Omitting it keeps
the original v1 dump and needs no replication privileges. Serial export
cannot capture coordinates. Supply direct global SELECT, TRIGGER and EVENT,
RELOAD (or applicable FLUSH_TABLES) and REPLICATION CLIENT. The replica
checks also read Performance Schema. Keep the backup private. File names,
GTID tags and server UUIDs may identify infrastructure.

The existing N readers start consistent read-only transactions under
FLUSH TABLES WITH READ LOCK. After all replies the owner reads status
before UNLOCK TABLES. A backup lock allowing DML cannot provide this
boundary. The owner and watchdog keep the same shared five-second budget
through unlock and peak connections stay at N+2. No disk writes for
metadata occur under lock. Missing grants, disabled binlogging, unsupported
status, a lost session or timeout fail the dump. Discard any directory
with `dump.partial`. There is no unlocked retry.

## Reading metadata

MySQL [8.0 SHOW MASTER STATUS](https://dev.mysql.com/doc/refman/8.0/en/show-master-status.html)
and [8.4 SHOW BINARY LOG STATUS](https://dev.mysql.com/doc/refman/8.4/en/show-binary-log-status.html)
provide File, Position (next event offset) and Executed_Gtid_Set
(the server-wide GTID_EXECUTED, possibly empty with GTIDs off).
The set covers other databases too. A single-schema dump does not prove
that every transaction in that set can be reconstructed.

```ini
[source]
SOURCE_LOG_FILE = "binlog.000003"
SOURCE_LOG_POS = 8721
executed_gtid_set = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee:1-24"
```

This uses a small subset of the INI keys in
[MyDumper v1.0.19-1](https://github.com/mydumper/mydumper/blob/v1.0.19-1/src/mydumper/mydumper_working_thread.c#L553-L661).
Upstream can comment out coordinates, add channel sections, connection
details and replication directives. Native output normalizes GTID list
line breaks, accepts ASCII alphanumeric, dot, dash and underscore binlog
basenames and omits connection settings. Only this project's loader is
intended here. The loader never interprets these values as SQL, sets GTIDs,
configures replication, performs PITR or promotes a server.

## Restricted replica mode

Use `--snapshot-position replica` only on an already quiesced SQL applier
in a simple, unfiltered, direct GTID topology without manual skips, injected
transactions, source switches or unresolved recovery. The exporter never
changes replication. MySQL 8.0.27+ or 8.4 must expose
[GTID_ONLY](https://dev.mysql.com/doc/refman/8.4/en/performance-schema-replication-connection-configuration-table.html).
Require one default channel, GTID mode ON, auto-position, persisted file
coordinates, at most one configured worker, a stopped error-free SQL
thread and contiguous untagged GTIDs from 1 including the source UUID.
These checks cannot establish historical operator actions. Avoid this
mode if topology history is unknown.

The additional `[replication]` section gives SOURCE_LOG_FILE and
SOURCE_LOG_POS from Relay_Source_Log_File and Exec_Source_Log_Pos in
[SHOW REPLICA STATUS](https://dev.mysql.com/doc/refman/8.4/en/show-replica-status.html).
Receiver offsets and retrieved GTIDs can run ahead. Parallel execution
can leave gaps and make the execution offset just a low-water mark.
Ambiguous configurations fail the requested mode. Use local mode for
only the server's own coordinates.

## Integrity and reproduction

Only captures use native v2. The first manifest entry hashes the exact
uncompressed `metadata` bytes (1 MiB maximum) and the footer counts it.
SQL files still support plain, gzip and zstd. Earlier readers reject v2.
Legacy MyDumper metadata remains separate and unverified. SHA-256 detects
accidental damage, not deliberate replacement of both inventory and files.
Delta pack and materialize preserve the target version, including addition,
replacement or removal of metadata. A changed position changes the resume
binding even if every SQL byte is identical.

On a disposable Linux test host with Docker, Python 3 and MySQL 8 client
tools, run `cargo build --locked`, then `python3 tests/position.py 8.0`
and `python3 tests/position.py 8.4`. Each invocation creates three private
servers on random loopback ports. It checks marker prefixes against a
separate status and global GTID observer, the next binlog event, gzip
delta reconstruction, a zstd replica restore with a receiver ahead of
the applier, refusal paths, incomplete output and post-failure writes.
