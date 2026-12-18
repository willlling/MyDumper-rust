# Native MySQL 8 spatial columns

Use the normal native export and empty-instance restore commands with a
trusted, immutable snapshot. Plain SQL, gzip and zstd use the same format.
The supported InnoDB columns are GEOMETRY, POINT, LINESTRING, POLYGON,
MULTIPOINT, MULTILINESTRING, MULTIPOLYGON and GEOMETRYCOLLECTION
(MySQL prints `geomcollection`). NULL and empty geometry collections are
distinct. The original SHOW CREATE TABLE retains SPATIAL keys and the
difference between no SRID constraint and an explicit SRID 0 or 4326.
An unconstrained column may contain both supported SRIDs.

The exporter writes the exact MySQL binary value as one `X'…'` token.
The first four bytes are the little-endian SRID. The rest is the stored
two-dimensional WKB. MySQL accepts these bytes directly in a spatial column.
No constructor, coordinate conversion or textual float formatting is needed.
For EPSG:4326 the stored pair is longitude then latitude, even when default
WKT input and output follow latitude then longitude. Resume fingerprints
include the SRID prefix and every coordinate bit.

## Limits and failures

- Only SRIDs 0 and 4326 are accepted. No other built-in SRS, custom SRS,
  SRS definitions or expression defaults are exported. Even an empty table
  with an unsupported declaration fails. Discard any failed partial dump.
- Native ordinary restore (including dry run), batch and resume validate
  spatial declarations and complete rows before creating tables. Checks
  cover type, SRID, nullability, little-endian structure, finite coordinates,
  geographic bounds, closed rings and at most 32 nested child levels.
  They do not establish topological validity or authenticate trusted DDL.
  An edited dump with a recomputed checksum and different valid values
  cannot be distinguished from another backup.
- Ordinary and batch restore of spatial tables require canonical native
  rows up to 16 MiB minus 256 bytes including hex expansion and a table
  schema up to 16 MiB. Existing packet, batch and resume limits still apply.
  Database remapping (`-B`) rejects spatial DDL before creating the database.
  Upstream SQL and non-MySQL formats are outside this guarantee.

## Reproduce

Run `cargo build --locked` and `python3 -Bu tests/spatial.py` with MySQL
8.0 or 8.4 server and client tools on PATH. The test creates two private
loopback servers in a temporary directory. It compares SHOW CREATE, catalog
SRIDs and indexes, HEX(column), ST_SRID, ST_AsWKB, geometry type, WKT and
longitude/latitude. It interrupts a real transaction, changes committed
values and checks for zero additional writes on rejection before retrying.
The Linux spatial workflow runs the same test with networking disabled.
