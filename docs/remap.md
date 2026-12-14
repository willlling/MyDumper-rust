# Restore one native backup under a new name

Use this mode on a trusted MySQL 8 server on local TCP (127.0.0.1, no TLS).
The server can contain other databases, including the original database.
Reserve the destination name and its case variants for this restore. Keep
other clients from changing the destination, grants or server endpoint
throughout the operation. The MySQL advisory lock coordinates participating
loaders only.

Use a private shell with tracing off. The account needs a direct global
`SHOW DATABASES` grant for a complete inventory, plus `CREATE` and `INSERT`
on the new database. Role-only visibility is insufficient.

```bash
set +x
read -r -p 'Destination user: ' MYLOADER_USER
read -rs -p 'Destination password: ' MYLOADER_PASSWORD
export MYLOADER_USER MYLOADER_PASSWORD
cargo run --locked -- backup --execute --port 3307 -B shop_copy --threads 4
unset MYLOADER_USER MYLOADER_PASSWORD
```

Use `--target-database` in place of `-B` for the long spelling. The argument
order above is required. Threads are optional (1–32, default 1). Choose a
different name from the source, with 1–64 ASCII letters, digits or underscores.
System schemas and `_myloader_rs_v1` are reserved. The loader rejects existing
names even if empty or differing only by case. Without this option the
ordinary restore still requires an empty instance. Login paths, dry runs,
batch mode and both receipt modes cannot be combined with this option.

## Accepted input

Use one **trusted, immutable, sealed** native dump produced by this project's
exporter. SHA-256 detects changes but cannot establish who produced a dump.
The loader checks the inventory, schema and all rows before connecting and
rechecks file digests while loading. Plain, gzip and zstd are supported.

* Only the database identifier in canonical MySQL 8 CREATE DATABASE changes.
  Keep utf8mb4, optional collation and standard encryption clauses.
* Tables must use the exporter's unqualified SHOW CREATE format with InnoDB,
  utf8mb4, ordinary columns, simple primary, unique or secondary keys and
  optional auto-increment, collation and comments. Use simple ASCII identifiers
  for keys too. Expressions, foreign keys, partitioning, extra table options,
  executable SQL in table definitions and semicolons in DDL are unsupported.
* Every connection selects the new database before executing table SQL.
  The loader checks exact table names, column order and native row literals.
  It rejects qualified SQL (even source-qualified), embedded USE statements
  and custom SQL. The exporter emits unqualified table names. Names in
  values, defaults, comments and column identifiers stay intact.

## Failure and verification

A plain CREATE DATABASE arbitrates races. The loader never drops, truncates,
reuses or automatically removes a database. DDL commits independently and
each data file uses one transaction. On failure, in-flight workers can still
commit. Inspect the destination, including after a connection failure with
unknown commit status. Retry with another unused name. Verify SHOW CREATE
and ordered rows against the source snapshot before allowing clients to use it.

Run `cargo build --locked` then `bash tests/delta-mysql8.sh` on a private
test host with the MySQL 8 client and mysql_config_editor, Python 3 and Docker
(or a local MySQL 8.0 distribution on macOS). The script starts two disposable
servers, restores the original name first, then exercises remapping, checks
sentinels and re-exports and restores the renamed result.
