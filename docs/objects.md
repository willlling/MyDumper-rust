# Restore same-schema foreign keys, views and triggers together

Use `--objects` on both sides for one database of simple InnoDB integer
tables. Each of the three object types is optional. The flag is last.
Use matching Oracle MySQL 8.0 or 8.4 installations, a trusted immutable
directory and separate [private connection files](connections.md) with
the same existing account. The destination must be disposable, exclusive
and free of user databases. Freeze DDL, grants and configuration on both
sides and stop replication and other target users. The advisory lock only
coordinates cooperating loaders. For exact AUTO_INCREMENT counters also
pause source writes.

```sh
cargo build --locked
target/debug/mydumper-rs backup --database shop --defaults-file /private/source.cnf --rows-per-file 500 --compress zstd --objects
target/debug/myloader-rs backup --dry-run --objects
target/debug/myloader-rs backup --execute --defaults-file /private/target.cnf --objects
```

Omit `--compress zstd` for plain SQL or use `--compress gzip`. This is
serial export from a single read-only consistent snapshot. Metadata is
outside the row snapshot. Use the default snapshot policy. No position
capture, parallelism, login path, remapping, batch, append, swap, resume,
delta, filtering or legacy input. Do not concatenate older mode flags.

## Accepted objects and permissions

* Apply the [trigger table and database restrictions](triggers.md), with
  additional support for composite primary keys and named regular and
  unique indexes over whole columns (up to 16 columns). Use simple ASCII
  names. No generated or invisible columns, comments or other table options.
* [Foreign keys](foreign-keys.md) require a matching primary or unique
  parent key, a child index beginning with the referencing columns and
  matching integer types and signedness. SET NULL needs nullable columns.
  Cycles and self-references work. Cross-schema references fail.
* [Views](views.md) are SQL SECURITY INVOKER projections from a single
  table or view, with the original definer, aliases and character context.
  Missing columns, cycles and external dependencies fail.
* [Triggers](triggers.md) are BEFORE INSERT or BEFORE UPDATE assignments
  to NEW columns. Preserve ACTION_ORDER, original definer, SQL mode,
  charset and collations. Creation timestamps change.
* Reject routines and events, MyISAM and MEMORY. The separate
  [stored program](programs.md) and [locked table](locked.md) formats
  cannot be combined with this archive.
* Use lower_case_table_names=0, no partial revokes or filtered metadata
  and no automatic invisible primary keys. Both accounts need direct global
  SELECT, REFERENCES, UPDATE, TRIGGER and SHOW VIEW. Source also needs
  EVENT. Target also needs CREATE, INSERT, ALTER and CREATE VIEW, plus
  SUPER when binary logging requires it for trigger creation. Use these
  grants only in isolation. CURRENT_USER() must equal all stored definers,
  including host. No accounts or grants are transferred. Audit grants
  and roles separately.

## Integrity and failures

`objects.manifest` starts with `mydumper-rs objects-v1 sha256`. It binds
`triggers.json`, `views.json` (including empty catalogs), then every
`.objects.native.sql` file with optional .gz or .zst suffix in plan order
by stored SHA-256, size and name, followed by the entry count. Older
loaders reject these filenames even if metadata disappears. Reject any
directory with `dump.partial`. Keep inputs private and unchanged. Hashes
detect damage but cannot authenticate the producer. Limits include 8 MiB
each for the manifest and trigger catalog, 4 MiB for views and 16 MiB
total decoded table DDL.

Both offline verification and execution check the inventory, definitions,
dependencies and all row streams before connecting. Execution checks
visibility, grants, identity, session settings and emptiness before DDL.
It uses a single connection with checks enabled. It creates the tables
with indexes, loads historical rows and adds the foreign keys. MySQL
checks existing rows at ALTER time. Offline verification cannot detect
orphan rows or guarantee server acceptance. After comparing the foreign
key catalog, table definitions, row counts and salted row fingerprints
(including duplicates), the loader builds views in dependency order and
checks their definitions and usability. Only then does it install and
compare triggers. Historical rows never fire restored triggers.

**Discard the whole target on failure.** DDL and inserts commit separately.
A lost connection can leave tables, rows, constraints, views or a prefix
of triggers, even when the client received no acknowledgement. Never
retry on a partial target.

After building, run `python3 -Bu tests/objects.py 8.0` and repeat with
`8.4` on Linux with Docker and a MySQL 8 client. Alternatively pass an
absolute MySQL bin directory and set OBJECT_TEST_TMP to a short private
path on a case-sensitive filesystem. Each run starts two private
socket-only servers. Set OLD_LOADER and OLD_DUMPER to previous binaries
to check compatibility and reproduce the original refusals.
