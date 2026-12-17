# Same-schema projection views

Use a trusted, private native dump and two disposable, isolated MySQL 8
instances on matching versions with matching configuration. The target
must be empty and exclusive. Provision the same account on both sides
before starting. Keep credentials in separate private client files.

```sh
target/debug/mydumper-rs backup --database shop --defaults-file /private/source.cnf --port 3306 --rows-per-file 10000 --compress gzip --views
target/debug/myloader-rs backup --dry-run --views
target/debug/myloader-rs backup --execute --defaults-file /private/target.cnf --port 3307 --views --threads 4
```

## What can be copied

* Use ordinary native InnoDB tables and the [staged FK schema subset](foreign-keys.md).
  Zero foreign keys is fine. At least one view is required.
* Each view must project named columns from one table or another view in
  the same schema. MySQL must render fully qualified column references
  and aliases in SHOW CREATE VIEW. Expanded stars, renamed columns and
  explicit column lists are supported. For example, these views can be
  restored after the child table and its foreign keys.

```sql
CREATE SQL SECURITY INVOKER VIEW `z child` (`key id`, `parent`)
  AS SELECT id, p FROM child;
CREATE SQL SECURITY INVOKER VIEW a AS SELECT `key id` FROM `z child`;
```

* The canonical form must use ALGORITHM=UNDEFINED, SQL SECURITY INVOKER,
  utf8mb4 and utf8mb4_0900_ai_ci. Default SQL SECURITY DEFINER views,
  other algorithms, CHECK OPTION, predicates, joins, expressions,
  functions (including dynamic or stored functions), subqueries and
  unrecognized syntax fail closed. No routines, triggers or events.
* Base object naming rules stay unchanged. View and output names allow
  spaces, escaped backticks and BMP characters. Avoid controls, backslashes,
  trailing spaces, slashes or dots in view names, and case collisions.
  Use exact column spelling. Limits are 1,024 views, 65,535 bytes per
  definition and 4 MiB for the uncompressed JSON array.
* DEFINER must match CURRENT_USER() on both sides, including host. Use
  ASCII letters, digits and underscores for usernames. Hosts can also
  contain dots, colons, percent signs and hyphens. The loader keeps the
  explicit account and never creates users or grants privileges. An
  invoker needs access to underlying objects. Audit account and role
  equivalence separately.

## Visibility and consistency

Freeze DDL, privilege changes and server configuration throughout export
and restore. The serial consistent snapshot covers InnoDB data. It cannot
freeze catalog definitions. Use case-sensitive servers
(`lower_case_table_names=0`), no partial revokes, no metadata filtering
and full catalog visibility. Both accounts need direct global SELECT and
REFERENCES. The source also needs SHOW VIEW, TRIGGER and EVENT globally.
The target additionally needs direct global SHOW VIEW, CREATE VIEW,
CREATE, INSERT and ALTER and all permissions required by the actual DDL.
Role-only grants are insufficient. These are broad privileges for an
isolated environment.

The exporter compares every parsed parent with VIEW_TABLE_USAGE and
rejects missing, extra or cross-schema edges, including visible inbound
references. External clients, dynamic SQL and dependencies hidden from
the account cannot be inventoried. Do not use this mode if visibility or
the freeze cannot be guaranteed.

## Format and failure handling

The v3 SHA-256 manifest covers `views.json` and all `.views.native.sql`
files (optionally gzip or zstd). Older readers reject the filenames.
Hashes detect corruption. They cannot authenticate SQL. Keep files
immutable, review them and trust the producer. Both dry-run and execution
validate the inventory, checksums, definition grammar, projected columns
and dependency order before target access. Only execution checks the
server and account. Use serial export without snapshot flags. Do not
combine with explicit `--foreign-keys`, remapping, batch loading, resume,
delta or upstream formats.

The loader creates base tables, waits for all data workers, adds and
checks foreign keys, then creates views in dependency order. It compares
SHOW CREATE VIEW including charset and collation and checks each view
with LIMIT 0. DDL commits independently. On failure discard the partial
target and start again. Never use a dump with `dump.partial`.

Run `cargo build --locked` and `bash tests/views.sh 8.4` (or 8.0) with
Docker and a MySQL 8 client. Alternatively set VIEW_TEST_BASE to the root
of a local MySQL distribution and TMPDIR to a private case-sensitive
filesystem for socket-only tests. Set OLD_LOADER to a previous binary
to also check its refusal.
