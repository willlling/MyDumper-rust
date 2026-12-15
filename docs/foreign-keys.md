# Restore native InnoDB foreign keys

Use a trusted, immutable backup of **one** database on matching MySQL 8
servers. Use the same source environment and private mysql login path as
in the README. The target must be empty, exclusive and disposable.

```bash
cargo build --locked
target/debug/mydumper-rs backup --database shop --port 3306 --rows-per-file 10000 --compress zstd --foreign-keys
target/debug/myloader-rs backup --dry-run --foreign-keys
target/debug/myloader-rs backup --execute --port 3307 --login-path restore_demo --foreign-keys --threads 4
```

Remove `--compress zstd` for plain files or use `--compress gzip`.
Use serial export with no concurrent DDL, privilege changes or object
filtering. At least one foreign key is required. Use ordinary native mode
for databases without foreign keys. Resume, batch loading, database
remapping, delta packaging, parallel export and legacy input are unsupported.

Both accounts need **direct global SELECT and REFERENCES**, case-sensitive
names (`lower_case_table_names=0`) and `partial_revokes=OFF`. Use a simple
account name with no @. Source TRIGGER and EVENT requirements still apply.
The loader also needs CREATE, INSERT, ALTER and privileges for table copies
during ALTER. A SELECT-only account cannot certify complete metadata.
Keep these broad grants confined to isolated test servers.

Every file ends in `.fk.native.sql` before optional compression. Older
loaders reject these names. The v1 manifest hashes the exact stored bytes
and covers the complete, original SHOW CREATE TABLE including its foreign
keys. No auxiliary SQL file is executed. SHA-256 detects accidental damage
only. Protect the directory and manifest against changes throughout use.

Export compares parsed declarations against KEY_COLUMN_USAGE and
REFERENTIAL_CONSTRAINTS before sealing. Incoming and outgoing cross-schema
references fail. Use ASCII letters, digits and underscores for identifiers,
including constraint symbols. Use ordinary primary or unique parent keys.
The parser expects canonical MySQL 8 single-line entries, regular indexes
and InnoDB options, with at most 16 MiB total uncompressed table DDL.
CHECK constraints, versioned comments, multiline literals and unfamiliar
syntax can fail export. The native type and object restrictions still apply.

Offline validation checks the inventory, digests, streams and declarations.
It cannot establish referential integrity. Restore creates all tables with
the supporting indexes but without foreign keys, waits for every data worker
to finish successfully, then adds constraints in binary name order. Each
ALTER explicitly enables session foreign key checks. InnoDB validates the
loaded rows, including self-references and cycles. A final ordered catalog
comparison covers names, both tables, column pairs and positions, DELETE
and UPDATE rules. MySQL omits the default NO ACTION in
[SHOW CREATE TABLE](https://dev.mysql.com/doc/refman/8.4/en/create-table-foreign-keys.html).

**Any failure leaves the target unusable.** Statements may have committed,
including earlier ALTERs. Discard the entire private instance and start
again on a fresh target after correcting the cause. Never continue on the
partial database or infer success from row counts or a sealed export.

With Docker and the MySQL 8 client including mysql_config_editor, run
`bash tests/foreign-keys.sh 8.0` and `bash tests/foreign-keys.sh 8.4` after
building. Each script creates and removes a private loopback container.
