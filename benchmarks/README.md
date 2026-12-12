# Release smoke test and single-table round trip

From the repository root with stable Rust, run the offline check on Linux
x86_64 or macOS arm64. It builds both binaries with the lockfile, plans the
shop restore, checks exporter help and requires exit 1 for port zero.

```sh
bash benchmarks/release.sh
```

For the database test use an unprivileged account on a disposable development
host with Python 3.9+, Oracle MySQL 8.0 (mysqld, mysql and mysql_config_editor)
and /usr/bin/time (GNU on Linux). Allow several GiB of free space. The Linux
job in .github/workflows/check.yml shows Ubuntu 24.04 package setup with
/usr as the MySQL base and a private server executable. On macOS put the
MySQL distribution's bin directory on PATH.

```sh
python3 -u benchmarks/mysql8.py
# Optional larger local run, allow more disk and time
python3 -u benchmarks/mysql8.py --rows 500000 --repeats 3
```

The script accepts 2–1,000,000 rows and 1–10 repetitions. It takes no server
address or credentials. Two local mysqld children use private directories
under target, random loopback ports, no option files and a generated password
set by a startup SQL file after offline initialization. The harness checks
both data directories and versions before loading data. Only the disposable
source undergoes a global read lock during parallel snapshot setup. The
loader checks for an empty target on every restore. After verification the
harness drops the target schema. Context managers stop both children and
remove temporary data on success, errors and normal interruption. A hard
kill can bypass cleanup.

## Measurement

* Each trial exports one static InnoDB table twice, alternating order across
  trials. The default 100,000 consecutive unsigned primary keys carry a
  decimal, nullable UTF-8 text and 384 bytes each (36.6 MiB total) derived
  from SHA-256 of the ASCII prefix `seed42:` and the decimal key. This
  repetitive payload is synthetic. Dumps are uncompressed.
* Compare one reader with two primary-key range readers, 10,000 rows per
  file. Check for the second range's first chunk. Both loads use the default
  single worker. Each result requires matching counts and a byte comparison
  of database and table DDL, table list and **all** ordered rows. HEX preserves
  every byte of text and binary fields, including the distinction from NULL.
* Wall seconds cover each release command including startup, manifest work
  and any mysql clients. Rows/s uses unrounded elapsed time. Bytes sum regular
  files including the manifest. Peak RSS in KiB comes from /usr/bin/time for
  mydumper-rs and myloader-rs respectively (GNU %M or macOS -l bytes divided
  by 1024). The loader measurement can include a waited-for mysql child's
  high-water mark. It is not a sum. The two database servers, fixture setup
  and external comparison are outside the measured commands.
* Servers share the host and retain warm caches. Binary logging is off and
  innodb_flush_log_at_trx_commit=2 relaxes durability for this disposable
  test. Single-row INSERT replay, local storage, competing work and cache
  state can dominate timings. Treat results as observations for this fixture.
  No throughput threshold or production capacity claim applies.

The existing workflow checks release builds on PRs and pushes to main.
Only Linux PRs run the database benchmark, twice per mode within the
20-minute release job. Measurements go to the job log.

## Example

Apple M1 Pro, 10 logical CPUs, 32 GiB RAM, macOS 27.0.1 arm64, Rust 1.100.1
release, MySQL Community Server and client 8.0.46, default arguments.
Each row below passed the full comparison for 100,000 records.

| Trial | Readers | Dump bytes | Dump s | Rows/s | Dump KiB | Load s | Rows/s | Load KiB |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 86947010 | 0.625 | 160109 | 8592 | 9.216 | 10850 | 40944 |
| 1 | 2 | 86947015 | 0.547 | 182839 | 12960 | 8.792 | 11374 | 40896 |
| 2 | 2 | 86947015 | 0.546 | 183158 | 13104 | 9.050 | 11050 | 40928 |
| 2 | 1 | 86947010 | 0.631 | 158395 | 8560 | 8.142 | 12282 | 40880 |

In this run the two readers saved about 80 ms per dump and used about
4.4 MiB more peak RSS. Restore took over eight seconds in every case.
