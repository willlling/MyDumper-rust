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
Keep grants and DDL stable throughout the export. The ordinary guard reads only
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

## Cancel one registered read

Only use this on a standalone MySQL 8.0 or 8.4 server you control. The
ordinary guard never cancels reads. To opt in, supply **one** ticket as the
last argument and a positive wait. For example, with the ticket prepared
below and the existing parallel export credentials:

```sh
target/debug/mydumper-rs backup --database shop --port 3306 --rows-per-file 10000 \
  --threads 4 --allow-global-read-lock --long-query-guard 30 --long-query-wait 5 \
  --kill-long-queries "$ticket"
```

Here the wait bounds verification and confirmation. Cancellation is immediate
after two matching samples. There is no grace period or search for a future
match. Use the ordinary guard if you want to wait for natural completion.

### Reader contract

Use a fresh, dedicated connection with the same MySQL user as the exporter,
on the same server and default database. No pool, proxy routing, reconnect,
temporary tables, pipelining, prepared or multi-statements, retries or
keepalive commands. Use the existing grants only. Direct PROCESS and RELOAD,
the usual parallel export privileges and visibility into Performance Schema
are required. Do not grant administrative kill rights. Keep schema,
instrumentation and grants stable.

Generate a fresh random 128-bit nonce (32 lowercase hex digits, for example
with `openssl rand -hex 16`). Replace NONCE in both places. Send these as
separate commands, preserving comments, spacing and case. Check that the
lock result is 1 and pass the UUID, connection ID, nonce and intended
template/table to the operator through a trusted channel.

```sql
USE shop;
SET SESSION transaction_read_only=ON, SESSION autocommit=ON;
SELECT GET_LOCK('md:NONCE',0), @@server_uuid, CONNECTION_ID();
SELECT /*md:NONCE*/ COUNT(*) FROM `orders`;
```

The exact wire text excludes the delimiter and newline. Mode `count` uses
the SELECT above. Mode `scan` replaces `COUNT(*)` with `*`. Mode `paced`
adds ` WHERE SLEEP(1)=0` to the count for slow synthetic tests. Only one
backtick-quoted InnoDB base table in the export database is supported.
Use letters, digits and underscores in its name.

**Keep the socket open and idle after the read ends**, even on interruption,
natural completion or a failed export. Never issue another command. Close
the connection only after the operator confirms the attempt has ended and
no cancellation is outstanding. Disconnect releases the registration lock.
Allow one operator and one attempt per registration. Discard the ticket
after use. The nonce is a correlation value visible in process lists and
command arguments. It is not a credential. Never include secrets.

### Operator verification

While the read runs, independently check the server and connection supplied
by the reader. Substitute the agreed nonce and connection number below.
Require exactly one row and the agreed UUID. Use the observed thread and
event numbers for this read only.

```sql
SELECT @@server_uuid, t.PROCESSLIST_ID, t.THREAD_ID, s.EVENT_ID
FROM performance_schema.threads t
JOIN performance_schema.events_statements_current s USING (THREAD_ID)
WHERE t.PROCESSLIST_ID=123 AND t.PROCESSLIST_ID=IS_USED_LOCK('md:NONCE')
  AND s.END_EVENT_ID IS NULL AND s.EVENT_NAME='statement/sql/select';
```

Set `ticket` to `UUID:CONNECTION:THREAD:EVENT:NONCE:count:orders` with those
values. Confirm the intended mode and table directly with the reader.
The exporter compares the full statement on the server and receives only
counts. It checks session variables and an active read-only autocommit
transaction associated with this event. Missing observations, a changed
identity or query, a completed or young read, and any other statement
meeting the guard threshold across databases abort the attempt.

MySQL [KILL QUERY](https://dev.mysql.com/doc/refman/8.4/en/kill.html)
targets the current command by connection ID. **The final sample and the
kill cannot be atomic.** A replacement command or a disconnected and
reassigned ID in that gap could interrupt unrelated work. The dedicated
connection contract is essential. Do not opt in if it cannot be enforced.
New blockers can also appear after sampling.

The exporter sends at most one KILL QUERY and requires error 1317 on that
event, the original idle connection still holding its lock, and a clear
guard sample before FTWRL. No fallback or retry occurs. The existing
watchdog remains separate and can only close the exporter's own lock
connection. A timeout, lost reply or later backup failure can leave a read
already interrupted and an unusable partial backup. Check both sessions and
discard partial output. A failed export cannot roll back cancellation.

Run `python3 -B tests/cancel_read.py` with the local tools described below
or `python3 -B tests/cancel_read.py --docker 8.4` with Docker and MySQL
client tools. Linux CI runs the latter for 8.0 and 8.4.

## Reproduce

After `cargo build --locked`, run `python3 tests/query_guard.py` with MySQL 8
mysqld, mysql and mysql_config_editor on PATH. The script starts its own
temporary server on a random loopback port. It checks privileges, a long
read in another database, concurrent writes, lock contention, rejection of
partial backups, and a split snapshot restored into an empty instance.
