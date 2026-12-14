# Check active statements before parallel export

With the usual export credentials and a new output directory, for example:

```sh
target/debug/mydumper-rs backup --database shop --port 3306 --rows-per-file 10000 \
  --threads 4 --allow-global-read-lock --long-query-guard 30 --long-query-wait 10
```

Append the guard options last, after any `--split-primary-key`. The default
without these options is unchanged. Both `--threads 2..16` and explicit
`--allow-global-read-lock` remain mandatory for guarded export.

* `--long-query-guard N` sets an inclusive age threshold in whole seconds
  (1–86400). One matching statement aborts the export before requesting
  FLUSH TABLES WITH READ LOCK (FTWRL).
* `--long-query-wait W` (0–300 seconds, default 0) instead allows polling
  every 250 ms until a clear sample arrives. Zero takes one sample. A positive
  budget starts before the first sample, uses a monotonic clock and rejects
  even a clear response arriving after expiry. No global lock is requested
  while polling.

The account needs a direct global PROCESS grant in addition to the normal
parallel export grants. MySQL can silently filter the process list without
PROCESS. The guard rejects missing or ambiguous direct grants (including
accounts containing an extra @), a missing observer row and query errors.
Keep grants and DDL stable throughout the export. The observer reads only
counts across all databases from MySQL 8 INFORMATION_SCHEMA.PROCESSLIST.
It excludes itself and checks Query, Execute, Prepare and Fetch commands.
Idle sessions, daemons and binlog streams are outside this check. TIME is
seconds in the current state. State changes can reset it, and idle open
transactions are outside this protection.

The observer closes before the lock owner and watchdog connect. Connection
setup and privilege checks are separate from polling. Observer connect and
socket operations each have a 5 s timeout, so an in-flight operation can
delay exit. A sample cannot prevent new work or races during control
connection setup. Writes may still queue while FTWRL waits. The existing
3 s session metadata lock timeout, 6 s lock session idle timeout and shared
5 s acquisition-through-unlock budget still apply. The watchdog targets
only this export's lock connection on failure or expiry. No global
settings change. A stalled server can delay cleanup. Verify server state
before retrying and discard partial output.

## Reproduce

After `cargo build --locked`, run `python3 tests/query_guard.py` with MySQL 8
mysqld, mysql and mysql_config_editor on PATH. The script starts its own
temporary server on a random loopback port. It checks privileges, a long
read in another database, concurrent writes, lock contention, rejection of
partial backups, and a split snapshot restored into an empty instance.
