# Replace named InnoDB tables on an isolated instance

This mode replaces definitions and all rows, including replacement with an
empty table. It only changes explicitly listed names in the original schema.
It never deletes an object, appends rows to live tables, retries a cutover or
uses the resume ledger. Ordinary restore still requires an empty instance.

## Before starting

* Use only a private disposable MySQL Community 8.0 or 8.4 instance with
  standard, unmodified system schemas. Disable TCP, X Protocol, binary
  logging, replication, scheduled jobs and any external writers. Restrict
  the server socket and parent directory to the operator. Require Performance
  Schema, no partial revokes, no init_connect or generated invisible PKs.
* Stop clients and freeze DDL, data, accounts, grants, plugins and configuration
  until manual verification finishes. Quiesce readers too. The advisory lock
  coordinates cooperating tools. The foreground session and metadata checks
  are snapshots and cannot enforce this freeze. Do not proceed if exclusivity,
  storage capacity for both copies or object visibility is uncertain.
* Use a trusted immutable single-schema native export from mydumper-rs.
  Keep an independent backup of the existing target. Authenticate provenance
  separately. The manifest checks integrity, not origin. The tool scans the
  entire dump, including unselected tables, before opening the socket.
  Plain, gzip and zstd native chunks are supported. The restricted SHOW CREATE
  grammar shared with [database remapping](remap.md) accepts simple utf8mb4
  InnoDB tables, including multi-column integer, decimal, text and binary
  layouts and ordinary indexes. Both old and incoming definitions must pass.
  Exact SHOW CREATE differences, including AUTO_INCREMENT, can block a swap.
* Require direct global SELECT, SHOW DATABASES, SHOW VIEW, PROCESS, TRIGGER,
  EVENT, ALTER, CREATE, INSERT and DROP and no active roles. MySQL requires
  DROP for rename. Use this powerful account only on a disposable private
  instance. Reject table/column grants anywhere in the target schema, inbound
  and outbound foreign keys involving it, and any user views, routines,
  triggers or events across user schemas. No cross-database mapping.
* Staging and retained names are **ordinary persistent tables**. All applicable
  global, schema and wildcard grants (including through roles) can expose
  their contents, even after a failure. Check every principal and keep the
  instance isolated until every copy and residual object has been reviewed.
  Name secrecy provides no access control.

Record the trusted server UUID, exact CURRENT_USER(), schema, SHOW GRANTS,
SHOW CREATE TABLE, row counts and independent content checks for each live
and neighboring table. Confirm the socket leads to that server. Close the
inspection session. Set MYLOADER_USER and MYLOADER_PASSWORD privately.

```sh
myloader-rs /private/export --execute --socket /private/mysql.sock \
  --confirm-target "$EXPECTED_UUID" 'operator@localhost' shop --exclusive \
  --replace-tables a:stage_a:original_a,b:stage_b:original_b
```

For one table use just `a:stage_a:original_a`. Each triple gives the live,
staging and retained name in that order. Use distinct lowercase ASCII letters,
digits and underscores, 1–64 bytes per identifier. Pick unused staging and
retained names outside the backup. Keep the exact command and printed mapping.
No other restore options combine with this mode.

Only the table identifier in CREATE and INSERT changes. Each chunk commits
separately into staging. The loader compares SHOW CREATE and rereads every
staged row against verified native bytes using a fresh salted SHA-256 multiset
and count, including duplicates and NULLs. It rechecks the guard and definitions
then issues one InnoDB RENAME TABLE containing every pair. It checks the live
and retained definitions after acknowledgement.

## Failure and recovery

Keep the target frozen. A failure before submission can leave partial stages.
A disconnect, timeout or crash during submission has **unknown outcome**.
Even a nonzero exit can follow a successful switch. Never rerun automatically.
Reconnect independently and verify identity, privileges, all names and data.

```sql
SELECT @@server_uuid, CURRENT_USER();
SHOW GRANTS;
SHOW FULL TABLES FROM shop;
SELECT name, table_id FROM information_schema.innodb_tables
 WHERE name LIKE 'shop/%' ORDER BY name;
SHOW CREATE TABLE shop.a;
SELECT COUNT(*) FROM shop.a;
```

Repeat definition, count and full content checks for every present name and
both sentinels. Compare ordered keys and HEX of binary/text fields or complete
row multisets for keyless tables with the saved originals and source export.

* Before cutover, both live tables match the originals and neither retained
  name exists. Stages may be absent, partial or complete.
* After cutover, both live tables match the export, both retained tables
  match the originals and both staging names are absent.
* For mixed or ambiguous evidence stop and investigate offline. Preserve every
  copy. Resolve any subsequent writes separately before considering reversal.

Only after proving the second state, rechecking dependencies and access, and
confirming fresh, unused parking names, an operator can reverse both swaps
together while preserving the replacements. Adapt every name to the recorded
mapping and repeat all checks afterwards.

```sql
RENAME TABLE shop.a TO shop.park_a, shop.original_a TO shop.a,
             shop.b TO shop.park_b, shop.original_b TO shop.b;
```

Run `cargo build --locked` then `python3 tests/swap.py` with local mysql and
mysqld on PATH, or add `8.0` or `8.4` for Linux Docker. Tests create two
private servers and inject staging corruption and lost RENAME responses.
