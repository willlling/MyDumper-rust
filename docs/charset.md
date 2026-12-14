# Mixed character sets in native backups

Use the same native commands, v1 manifest and trusted empty target as for
utf8mb4. Database and table defaults and individual text columns may use
utf8mb4, utf8mb3, latin1 or gbk. Keep compatible MySQL 8 versions and
collations on both sides. The exporter rejects other character sets even
on an empty database or a table with only numeric columns. Older servers
reporting the ambiguous name utf8 are outside this scope.

SHOW CREATE runs in utf8mb4 with quoted identifiers and backslash escapes.
The loader sends that DDL unchanged, including defaults, comments, indexes
and collations. MySQL may print an inherited character set explicitly on a
second SHOW CREATE. Check the effective column metadata as well as the SQL.
A missing target charset or collation is a DDL error. Discard a failed
target. The tools do not emulate collations or translate between versions.

A normal utf8mb4 result would turn latin1 80 into E282AC and gbk 815C
into E4B997. The exporter disables result transcoding during scans of
tables with these columns. Hex literals carry the source bytes to the
declared text columns. BLOBs stay binary. Resume verification also reads
the original bytes, so even a case change under a case-insensitive collation
is significant. CHAR follows MySQL's normal trailing-space retrieval rules.

MySQL can store some unmapped GBK byte pairs, such as A140. For latin1
and gbk the exporter compares each value with a conversion to utf8mb4 and
back using binary equality, in the same scan. It checks constant defaults
separately via DEFAULT(column), including on empty tables. A mismatch
leaves an incomplete dump. This costs conversion work on the server.
A source that already replaced invalid input before export cannot recover
the original input. Keep strict mode when writing source data.

## Reproduce

Run the MySQL job in .github/workflows/check.yml or, with its dependencies
installed, run the following from the checkout.

```sh
cargo build --locked
bash tests/mysql8.sh
```

The charset fixture in tests/charset.sh uses the job's private pair of
containers with different default character sets and time zones. It checks
DDL, metadata, ordering, uniqueness, inserted defaults, HEX and CHAR_LENGTH
after ordinary, batched and resumable restores. It also exercises keyless
duplicates, NULLs, empty tables, invalid input, lossy values and defaults,
and a same-count change to committed data.
