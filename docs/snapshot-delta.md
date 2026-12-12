# Retain native snapshots as file deltas

Use two completed, consistent `mydumper-rs` exports of one database. Keep A
and the delta together. B can be discarded after verifying recovery.

```sh
cargo build --locked
target/debug/mydumper-delta pack A B A-to-B
target/debug/mydumper-delta materialize A A-to-B recovered-B
diff -r B recovered-B
target/debug/myloader-rs recovered-B --dry-run
```

For a chain, pack B and C separately. Materialize A → B first, then supply
recovered-B as the base for B → C. Each step needs a fresh output directory
and space for a full restore. Apply only the final snapshot to an empty
instance using the usual trusted `myloader-rs --execute` workflow.

## What is saved

Both exports still read the full database. Pack verifies all source files,
then copies whole changed or new files. It compares exact filenames, sizes
and SHA-256, so an update to an old key or a late insert below the maximum
key is covered. A primary-key watermark would miss these changes and deletes.
Materialization follows only B's inventory, including sparse chunk numbers,
schema changes and empty tables. A missing table or chunk disappears. File
boundaries and row ordering affect reuse. In an ordered export, a deletion
in one chunk and an insertion several chunks later can shift every intervening
chunk by one row, requiring each of those files to be copied in full.
There is no binlog position,
transaction replay, point-in-time recovery or proof of chronological order.

The counters report SQL bytes only. Reused bytes come from A. Written bytes
count the changed payload during pack and all SQL during materialization.
Metadata costs extra, so a small or heavily rewritten snapshot may grow.
Memory holds bounded inventories and manifests (up to 100,000 SQL files per
snapshot). SQL streams directly to new files without staging a third dump.

## Format and trust

* `target.manifest` is the exact native v1 manifest of B. The other payload
  files are precisely its new or changed SQL entries, with original names.
* `delta.complete` consists of three LF-terminated lines, `mydumper-delta v1 sha256`,
  `base <hex>`, `target <hex>`. Each digest covers the corresponding complete
  manifest bytes. A directory with `dump.partial` is always incomplete.
* Inputs require the shared native validator. This baseline supports plain
  `.native.sql`. Legacy and upstream dumps are excluded, even when the loader
  accepts them. Compressed native files require compression support in the
  shared scan on both export input and reconstructed output. This check was
  run only on plain snapshots.
* Use private, stable paths on Unix filesystems with exclusive file creation
  and directory fsync. Input roots and entries must be real directories and
  regular files respectively. Hard links are rejected. Keep parent paths
  trusted and prevent concurrent changes. Hashes detect corruption, but a
  writer can replace SQL and recompute all hashes. Authenticate the source
  separately before executing anything.
* Output must be absent and outside the inputs. The writer syncs files and
  directory entries before removing the partial marker and syncing again.
  Discard failed outputs, including on storage errors. Never remove a marker
  by hand. No in-place updates or automatic cleanup of old snapshots occur.

## Reproduce the checks

```sh
cargo test --locked --test delta
cargo build --locked
bash -n tests/delta-mysql8.sh
bash tests/delta-mysql8.sh
```

Cargo CI includes the offline cases. On pull requests and pushes to main,
the Linux MySQL job also runs the two-server delta test. The integration
script needs MySQL 8.0 client tools including `mysql_config_editor`. On Linux
it launches two Docker containers from `mysql:8.0`. On macOS put a MySQL 8.0
distribution's bin directory on PATH and provide Python 3. Run only on a
trusted single-user test host. Temporary servers use random loopback ports
and disposable passwordless root accounts. The script accepts no external
database endpoint and removes its servers and data on exit.

On macOS with MySQL 8.0.46 on both sides, the fixture reused 659 SQL bytes
and wrote 1,312 SQL bytes. Including metadata the delta was 2,489 bytes
versus 2,981 for B. Recovery wrote 1,971 SQL bytes. The directory diff and
the database comparison (database and table DDL, table list, every column,
NULLs, binary values and sorted duplicate rows without a key) were empty.
A wrong base and a damaged chunk both failed the loader dry run.
