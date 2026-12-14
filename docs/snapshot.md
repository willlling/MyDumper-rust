# One reader without a global read lock

Use a trusted loopback source and the environment variables from the
[export instructions](../README.md#export-one-database-with-mydumper-rs).
Choose one final flag after optional compression.

```sh
mydumper-rs plain --database shop --port 3306 --rows-per-file 10000 --no-locks
mydumper-rs guarded --database shop --port 3306 --rows-per-file 10000 --compress gzip --backup-lock
```

Both modes reuse the default single reader. One read-only REPEATABLE READ
transaction starts WITH CONSISTENT SNAPSHOT before catalog discovery.
InnoDB consistent reads share one row version boundary across tables even
if other sessions commit writes during export. Neither mode requests FTWRL.
Parallel exports still require explicit global read lock consent. Combining
either flag with threads, splitting or another mode fails before output
creation. There is no fallback after a privilege or lock error.

## Direct grants

For an existing dedicated account on MySQL 8.0.20+ or 8.4, the minimum
accepted direct grants for the first command are

```sql
GRANT SELECT, TRIGGER, EVENT ON shop.* TO 'reader'@'localhost';
GRANT SHOW_ROUTINE ON *.* TO 'reader'@'localhost';
```

For the second command also grant `BACKUP_ADMIN ON *.*`. Neither mode
needs RELOAD, SUPER, FLUSH_TABLES, PROCESS or LOCK TABLES. Check the
actual account matched by the server with CURRENT_USER() and SHOW GRANTS.
Escape schema wildcard characters when granting privileges as appropriate
for the server's partial_revokes setting.

SELECT covers every table. TRIGGER and EVENT allow visibility checks and
also confer management powers. SHOW_ROUTINE exposes routine definitions
instance-wide. Restrict and protect these credentials. Global equivalents
are accepted, including global SELECT for routine visibility. The default
and parallel paths retain their original global SELECT, TRIGGER and EVENT
requirement.

## Limits

* **DDL without a backup lock.** Freeze schema changes throughout export.
  Normal metadata locks still apply. A concurrent change can fail the export
  or make the catalog and rows disagree. SHOW CREATE and AUTO_INCREMENT
  counters are outside the row snapshot. Pause writers for matching counters.
* **DDL with a backup lock.** The same reader acquires LOCK INSTANCE FOR BACKUP
  before the transaction and releases it after COMMIT, before manifest sealing.
  It can delay file-changing DDL across the instance for the whole export.
  It permits DML and some DDL. Keep schema changes paused. It cannot align
  snapshots across sessions. The exporting session sets lock_wait_timeout
  to three seconds per metadata lock attempt in both explicit modes. This
  does not cap total runtime or another session's wait. Set a separate
  timeout for DDL clients. Errors disconnect the dedicated reader and leave
  an incomplete export. Discard it and retry in a fresh directory.
* **Visibility.** Use a simple account name without @, direct grants and
  stable permissions. Role-only and per-table grants are insufficient.
  Avoid partial revokes, overlapping wildcard grants and filtered catalogs.
  The checks reject missing grants and visible unsupported objects. They
  cannot detect objects hidden by the server. Independently verify the
  inventory with an authorized administrator.

## Verification

On a private test host with MySQL 8 server and client binaries on PATH,
run `cargo build --locked` and `python3 -u tests/snapshot.py`. This starts
two disposable loopback servers and exercises denied grants, metadata
timeouts, concurrent DML, DDL and restores. Run `cargo test --locked --test snapshot`
for offline option checks.

MySQL references cover [consistent snapshots in 8.0](https://dev.mysql.com/doc/refman/8.0/en/commit.html)
and [8.4](https://dev.mysql.com/doc/refman/8.4/en/commit.html),
[backup locks in 8.0](https://dev.mysql.com/doc/refman/8.0/en/lock-instance-for-backup.html)
and [8.4](https://dev.mysql.com/doc/refman/8.4/en/lock-instance-for-backup.html),
[SHOW_ROUTINE](https://dev.mysql.com/doc/refman/8.0/en/privileges-provided.html)
and [metadata lock timeouts](https://dev.mysql.com/doc/refman/8.4/en/server-system-variables.html#sysvar_lock_wait_timeout).
