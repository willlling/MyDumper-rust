# MyDumper-rust

`myloader-rs` is an independent, sequential Rust loader for a small subset of
MyDumper directory backups. The filename conventions and phase ordering come
from the [MyDumper project's Restore Stages documentation](https://mydumper.github.io/mydumper/docs/html/restore_stages.html).
This is an unofficial implementation. It does not rewrite DDL or emulate all
MyLoader stages.

## Inspect a dump offline

Use stable Rust and Cargo. No external crates or MySQL installation are
needed for planning or tests.

```sh
cargo run --locked -- fixtures/shop
cargo run --locked -- fixtures/shop --dry-run
```

Both commands validate the directory and print the same plan without starting
a client. The sample creates one table and supplies three rows in two chunks.

```text
dry run (offline)
metadata present (ignored, completeness unverified)
4 SQL files
database shop-schema-create.sql
table    shop.items-schema.sql
data     shop.items.00000.sql
data     shop.items.00001.sql
```

## Accepted directory

Use a finished, immutable, flat directory with at most 100,000 readable,
nonempty, regular SQL files. Entries are processed in the following order.

| Stage | Filename | Expected trusted content |
| --- | --- | --- |
| 1 | `DB-schema-create.sql` | CREATE DATABASE for DB |
| 2 | `DB.TABLE-schema.sql` | CREATE TABLE for TABLE |
| 3 | `DB.TABLE.CHUNK.sql` | self-contained INSERT statements |

Within a stage, database and table names sort by ASCII bytes, then chunks
sort numerically (2 before 10). Names use 1–64 ASCII letters, digits or
underscores. System database names and case collisions are rejected.
Chunk numbers are unsigned decimal u64 values. Leading zeroes are accepted,
so 01 and 1 for the same table conflict. Tables require matching database
files and chunks require matching table files. Schema-only dumps are allowed.

The optional regular file `metadata` is reported and ignored. Missing chunks,
gaps, row counts, SQL syntax, object names inside SQL and dump completeness
are **not verified**. Check them independently. Unknown entries, including
partial metadata, symlinks, subdirectories, compressed files, subchunks,
unchunked data, LOAD DATA sidecars and separate view, trigger or routine
files, cause an error before execution. Do not rename unsupported files to
bypass validation.

## Execute on a fresh disposable instance only

Use a dedicated, empty, isolated MySQL 8 server bound to loopback, with no
concurrent writers. Never target an existing deployment. Review every SQL
file first. SQL runs verbatim with the account's privileges and could select
another database or destroy data. Use an account restricted to the intended
new schema, a trusted PATH and a trusted, unchanged dump directory.

Install Oracle's MySQL 8 `mysql` client and configure a dedicated
[login path](https://dev.mysql.com/doc/refman/8.0/en/option-file-options.html).
The editor prompts interactively and changes your local login file. Verify
the account, path and port before opting in. The example assumes a fresh
test server on port 3307 and an account named restore.

```sh
mysql_config_editor set --login-path=restore_demo --user=restore --password
cargo run --locked -- fixtures/shop --execute --port 3307 --login-path restore_demo
```

Use the option order shown. Login path names follow the identifier rules
above. The loader passes no password, removes MYSQL_PWD and uses
`--no-defaults` (MySQL still reads login paths, including default groups).
It forces TCP to 127.0.0.1 and disables reconnect and local infile.

Before sending SQL, a read-only query must report zero visible non-system
schemas. This guard cannot detect hidden schemas, a misconfigured login path
or concurrent changes. Isolation is essential. Each file gets a fresh
client process, with the filename's database selected for tables and data.
The loader streams bytes over stdin without a shell or SQL splitting. Plan
memory scales with file count. Client and server statement size limits still
apply. Client output is suppressed to avoid logging sensitive SQL. On failure
check the reported stage/file, exit status, login settings and server logs.

A failure stops later files. Earlier changes may persist, including part of
the failing file. Discard the instance and retry on another fresh one.
There is no rollback, resume, parallelism, dependency sorting, deferred
indexing, cross-file session state, checksum verification or SQL sandbox.

## Check locally

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

The Unix integration tests isolate PATH to a temporary fake mysql executable.
They exercise ordering, input rejection, preflight, streaming and failure
handling. Live MySQL interoperability remains unverified.
