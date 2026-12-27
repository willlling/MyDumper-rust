# Select databases and tables in one InnoDB snapshot

Use one trusted MySQL 8 source and an exclusive, disposable, empty MySQL 8
target. Freeze DDL and privilege changes before starting. Use matching
versions and server settings. The examples use private client files (mode
0600) containing a `[client]` section with `user` and `password`. Keep each
file outside the output directory. The normal connection options apply.

## Choose the scope

Run **one** export command. The directory must be new. The examples export
two named tables, everything except two tables, or both databases in full.

```sh
mydumper-rs backup --databases east,west --include-tables east.items,west.items --defaults-file source.cnf --port 3306 --rows-per-file 10000 --backup-lock
mydumper-rs backup --databases east,west --exclude-tables east.logs,west.logs --defaults-file source.cnf --port 3306 --rows-per-file 10000 --compress gzip --backup-lock
mydumper-rs backup --databases east,west --defaults-file source.cnf --port 3306 --rows-per-file 10000 --compress zstd --backup-lock
```

* Give one or more existing databases. A single database also works for
  filtered exports. The existing `--database DB` syntax remains unchanged.
* Use exact, case-sensitive names of 1–64 ASCII letters, digits or underscores.
  System databases, duplicates, case collisions, empty entries, whitespace,
  quoting, patterns and paths are rejected. Every filter must name an
  existing table in a listed database. A table name is local to its database.
* Choose at most one filter. An include list must cover every named database.
  An exclude list starts with all tables in each named database. Every
  database must contribute at least one table. A table with zero rows counts.
  No match or an unknown exclusion fails the export. There is no fallback.
* Use ordinary native InnoDB databases only. Catalog checks cover **all**
  tables in each named database, including skipped ones. Views, triggers,
  routines, events, other engines and foreign keys in either direction
  (even from another database) cause rejection. No dependencies are added.
  Only selected tables undergo native column and row checks. Storage
  placement directives (DATA DIRECTORY, INDEX DIRECTORY, TABLESPACE,
  ENGINE_ATTRIBUTE) are rejected even if a marker occurs in a comment.
  Applications
  must account for dependencies outside the catalog such as external code.
  Do not combine this mode with parallel, split, position or object options.

## Snapshot and permissions

Use a dedicated account with direct global SELECT, REFERENCES, TRIGGER,
EVENT and BACKUP_ADMIN, no partial revokes and a simple account name
without `@`. These broad privileges allow inspecting references from
unlisted schemas and confer management powers. Protect the account.
The exporter takes one instance backup lock, then starts one read-only
REPEATABLE READ transaction WITH CONSISTENT SNAPSHOT on that same
connection. All selected tables use this one read view. A transaction
that updates both databases is visible in both or neither. There is no
global read lock. DML may continue. As with the
[single reader](snapshot.md), a backup lock can delay file-changing DDL
instance-wide and permits some other DDL. Keep schema and grants stable.
SHOW CREATE and AUTO_INCREMENT counters are outside the row snapshot.
Pause writers if exact counter state is required.

The exporter commits, releases the lock and disconnects before sealing one
flat native v1 SHA-256 inventory (up to 100,000 SQL files total). On earlier
failure, disconnect releases locks. Discard any failed output, including
directories containing `dump.partial`. Retry in a fresh directory.

## Verify and restore the entire selection

```sh
myloader-rs backup --dry-run
myloader-rs backup --execute --defaults-file target.cnf --port 3307 --batch-native --threads 2
```

Compare the offline file list with the intended scope. The manifest covers
database definitions, table definitions and every compressed or plain chunk.
It detects missing, extra or changed files. It provides no authentication.
Use trusted, immutable SQL and a private parent directory only. The batch
path checks the native row grammar before execution. Restore uses the
original names. No merge, remapping, resume or selective replay is part
of this workflow.

For multi-database native restore use direct global SELECT, CREATE and
INSERT without partial revokes, a simple account name, case-preserving
names and automatic invisible keys disabled. A nonempty target is refused,
including a target with an unrelated database. Keep other clients out.
DDL commits implicitly. If execution fails, discard the entire target and
restart on a new empty instance. No cleanup drops or overwrites user data.

## Reproduce

After `cargo build --locked`, run `python3 -Bu tests/selection.py` with the
chosen MySQL 8 distribution's `bin` first on PATH. On Linux with Docker
and a MySQL client use `python3 -Bu tests/selection.py --docker 8.0` and
repeat with `--docker 8.4`. Each run starts and removes a private pair
on random loopback ports with disposable credentials. It commits a
cross-database update during export and compares the restored catalog,
DDL and every row with independent SQL queries.
