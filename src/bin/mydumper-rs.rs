use myloader_rs::compression::{Compression, Stream};
use myloader_rs::native::{check_json, Native, Projection};
use myloader_rs::{database, identifier, Plan, MAX_FILES};
use mysql::{prelude::Queryable, Conn, OptsBuilder, Value};
use std::{
    env,
    fs::{DirBuilder, File},
    io::{BufWriter, Write},
    path::Path,
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const HELP: &str = "Usage: mydumper-rs DIRECTORY --database DB CONNECTION --rows-per-file N [--compress gzip|zstd] [--threads 2..16 --allow-global-read-lock [--split-primary-key]]
CONNECTION: [--defaults-file FILE] [--socket PATH | --port PORT [--host HOST] [[--ssl-mode=VERIFY_IDENTITY] --ssl-ca CA [--ssl-cert CERT --ssl-key KEY]]].
Reads MYDUMPER_USER and MYDUMPER_PASSWORD unless using --defaults-file.";
const MODE: &str = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[path = "mydumper-rs/guard.rs"]
mod guard;
#[path = "mydumper-rs/temporal.rs"]
mod temporal;
use myloader_rs::spatial::Spatial;
use temporal::{Temporal, UTC};

#[path = "mydumper-rs/charset.rs"]
mod charset;
#[path = "mydumper-rs/exact.rs"]
mod exact;

// Never forward driver diagnostics (which can include SQL or account details).
fn source<T>(result: mysql::Result<T>) -> Result<T> {
    result.map_err(|_| "MySQL source operation failed".into())
}

#[derive(Clone, Copy)]
enum Column {
    Native(Native),
    Spatial(Spatial),
    Numeric,
    Bytes,
    Text,
    Temporal(Temporal),
}

struct Table {
    list: String,
    projection: Projection,
    check: String,
    columns: Vec<Column>,
    temporal: bool,
    integers: Vec<String>,
}

#[derive(Debug, PartialEq)]
struct KeyRange {
    low: i128,
    high: i128,
}

// Inputs are MySQL integers and the validated reader count (2..=16).
// Even a full BIGINT UNSIGNED domain and its exclusive end fit in i128.
fn ranges(min: i128, max: i128, readers: usize) -> Vec<KeyRange> {
    let width = max - min + 1;
    let parts = width.min(readers as i128);
    let boundary = |i| min + width * i / parts;
    (0..parts)
        .map(|i| KeyRange {
            low: boundary(i),
            high: boundary(i + 1) - 1,
        })
        .collect()
}

#[path = "mydumper-rs/locked.rs"]
mod locked;

#[path = "mydumper-rs/snapshot.rs"]
mod snapshot;
use snapshot::Snapshot;

struct Dump<'a> {
    triggers: bool,
    guard: Option<guard::Guard>,
    dir: &'a Path,
    db: &'a str,
    rows: usize,
    locked: Option<Duration>,
    compression: Compression,
    foreign: bool,
    views: bool,
    written: AtomicUsize,
    cancelled: AtomicBool,
    snapshot: Snapshot,
    selected: bool,
}

impl Dump<'_> {
    // Only the combined archive enables both catalogs. A separate suffix
    // prevents older readers from restoring a subset without the catalogs.
    fn objects(&self) -> bool {
        self.triggers && self.views
    }

    fn suffix(&self) -> &'static str {
        if self.objects() {
            ".objects"
        } else if self.triggers {
            ".trg"
        } else if self.views {
            ".views"
        } else if self.foreign {
            ".fk"
        } else {
            ""
        }
    }

    fn create(&self, stem: &str) -> Result<BufWriter<Stream<File>>> {
        if self.written.fetch_add(1, Ordering::Relaxed) >= MAX_FILES {
            return Err("too many SQL files".into());
        }
        if self.locked.is_some() {
            return self.create_locked(stem);
        }
        let mut out = self
            .compression
            .writer(File::create_new(self.dir.join(format!(
                "{}{stem}{}.native.sql{}",
                self.db,
                self.suffix(),
                self.compression.suffix()
            )))?)?;
        writeln!(out, "{MODE}")?;
        Ok(out)
    }

    fn schema(&self, stem: &str, ddl: &str) -> Result<()> {
        let mut out = self.create(stem)?;
        writeln!(out, "{ddl};")?;
        finish(out)
    }

    fn describe(&self, c: &mut Conn, t: &str) -> Result<Table> {
        let db = self.db;
        let (_, mut ddl): (String, String) =
            source(c.query_first(format!("SHOW CREATE TABLE `{db}`.`{t}`")))?
                .ok_or("missing table")?;
        if self.selected {
            selection::check_storage(&ddl)?;
        }
        type Metadata = (
            String,
            String,
            String,
            Option<String>,
            String,
            Option<String>,
        );
        let metadata: Vec<Metadata> = source(c.exec(
            "SELECT column_name,data_type,column_type,character_set_name,extra,
                    IF(data_type IN ('date','datetime','timestamp','time'),column_default,NULL)
             FROM information_schema.columns
             WHERE BINARY table_schema=? AND BINARY table_name=? ORDER BY ordinal_position",
            (db, t),
        ))?;
        if metadata.is_empty() {
            return Err("missing columns".into());
        }
        // Render the actual keyword so an older target cannot silently
        // ignore a versioned visibility comment. Check its count against
        // metadata before rewriting (a string literal can contain it too).
        let hidden = metadata
            .iter()
            .filter(|m| m.4.ends_with("INVISIBLE"))
            .count();
        let marker = myloader_rs::derived::MARKER;
        if hidden != ddl.matches(marker).count() {
            return Err("ambiguous invisible column metadata".into());
        }
        if hidden > 0 {
            ddl = ddl.replace(marker, "INVISIBLE");
        }
        let layout = myloader_rs::derived::projection(&ddl)
            .ok_or("unsupported type or generated expression")?;
        if metadata.len() != layout.writable.len() + layout.computed.len() {
            return Err("incomplete column metadata".into());
        }
        let writable = layout.list();
        // A legacy permissive write may have clipped or rounded a
        // materialized result. Compare in this same snapshot.
        let computed = layout
            .computed
            .iter()
            .map(|(name, expr)| format!("(`{name}` <=> ({expr}))"))
            .collect::<Vec<_>>();
        let mut checks = charset::Checks::default();
        let mut columns = Vec::new();
        let mut projection = Projection::default();
        let mut temporal = false;
        let mut names = Vec::new();
        let mut integers = Vec::new();
        for (name, kind, ty, charset, extra, default) in metadata {
            let hidden = extra.ends_with("INVISIBLE");
            let extra = extra
                .strip_suffix("INVISIBLE")
                .unwrap_or(&extra)
                .trim_end()
                .to_owned();
            if hidden && name.eq_ignore_ascii_case("my_row_id") && extra == "auto_increment" {
                // A name alone does not identify a GIPK. Reject any key
                // MySQL itself treats as one, even if declared by hand.
                source(c.query_drop(
                    "/*!80030 SET SESSION show_gipk_in_create_table_and_information_schema=OFF */",
                ))?;
                let visible: Option<u8> = source(c.exec_first(
                    "SELECT EXISTS(SELECT 1 FROM information_schema.columns
                     WHERE BINARY table_schema=? AND BINARY table_name=? AND BINARY column_name=?)",
                    (db, t, &name),
                ))?;
                source(c.query_drop(
                    "/*!80030 SET SESSION show_gipk_in_create_table_and_information_schema=ON */",
                ))?;
                if visible != Some(1) {
                    return Err("unsupported generated invisible primary key".into());
                }
            }
            if matches!(extra.as_str(), "VIRTUAL GENERATED" | "STORED GENERATED") {
                continue;
            }
            if hidden && extra.contains("DEFAULT_GENERATED") && Temporal::parse(&kind).is_none() {
                return Err("unsupported invisible default expression".into());
            }
            if let Some(ty) = Temporal::parse(&kind) {
                if !identifier(&name) || !ty.metadata(default.as_deref(), &extra) {
                    return Err(
                        format!("invalid temporal default or unsupported column in {t}").into(),
                    );
                }
                temporal = true;
                names.push(format!("`{name}`"));
                projection.push(&name, None);
                columns.push(Column::Temporal(ty));
                continue;
            }
            if Native::recognized(&kind) {
                let field = Native::parse(&ty).ok_or("unsupported native column type")?;
                if !identifier(&name) || !matches!(extra.as_str(), "" | "DEFAULT_GENERATED") {
                    return Err(format!("unsupported column in {t}").into());
                }
                if field.exact() {
                    if !extra.is_empty() {
                        return Err("unsupported exact column expression".into());
                    }
                    if matches!(field, Native::Enum(_) | Native::Set(_)) {
                        checks.add(&name, charset.as_deref().ok_or("missing member charset")?)?;
                    }
                    exact::default_value(c, db, t, &name, field, &mut ddl)?;
                }
                if field == Native::Json {
                    check_json(c, db, t, &name)?;
                }
                names.push(format!("`{name}`"));
                projection.push(&name, Some(field));
                columns.push(Column::Native(field));
                continue;
            }
            if !identifier(&name) || !matches!(extra.as_str(), "" | "auto_increment") {
                return Err(format!("unsupported column in {t}").into());
            }
            names.push(format!("`{name}`"));
            projection.push(&name, None);
            columns.push(match kind.as_str() {
                "tinyint" | "smallint" | "mediumint" | "int" | "bigint" => {
                    integers.push(name);
                    Column::Numeric
                }
                "decimal" => Column::Numeric,
                "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => {
                    Column::Bytes
                }
                "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" => {
                    checks.add(&name, charset.as_deref().ok_or("missing text charset")?)?;
                    Column::Text
                }
                kind if Spatial::recognized(kind) => {
                    let prefix = format!("  `{name}` ");
                    let field = ddl
                        .lines()
                        .find_map(|line| line.strip_prefix(&prefix))
                        .and_then(Spatial::parse)
                        .ok_or("unsupported spatial declaration or SRID")?;
                    Column::Spatial(field)
                }
                _ => return Err(format!("unsupported type or charset in {t}").into()),
            });
        }
        if names.is_empty() || names.join(",") != writable {
            return Err("inconsistent writable columns".into());
        }
        let mut check = checks.projection(c, db, t)?;
        if !computed.is_empty() {
            check.push_str(if check.is_empty() { "," } else { " AND " });
            check.push_str(&computed.join(" AND "));
        }
        // Each schema and data file is sent through a separate mysql session.
        let ddl = if temporal {
            format!("{UTC}\nSET SESSION explicit_defaults_for_timestamp=1;\n{ddl}")
        } else {
            ddl
        };
        self.schema(&format!(".{t}-schema"), &ddl)?;
        Ok(Table {
            check,
            list: names.join(","),
            projection,
            columns,
            temporal,
            integers,
        })
    }

    fn table(&self, c: &mut Conn, t: &str) -> Result<usize> {
        let table = self.describe(c, t)?;
        self.stream(c, t, &table, "", 0)
    }

    fn split_table(&self, readers: &mut [Conn], t: &str) -> Result<usize> {
        let db = self.db;
        let c = &mut readers[0];
        let table = self.describe(c, t)?;
        let keys: Vec<String> = source(c.exec(
            "SELECT column_name FROM information_schema.key_column_usage
             WHERE BINARY table_schema=? AND BINARY table_name=? AND constraint_name='PRIMARY'
             LIMIT 2",
            (db, t),
        ))?;
        let key = match keys.as_slice() {
            [key] if table.integers.contains(key) => key,
            _ => return self.stream(c, t, &table, "", 0),
        };
        // Text protocol preserves both signed and unsigned endpoints.
        let bounds: (Option<String>, Option<String>) = source(c.query_first(format!(
            "SELECT MIN(`{key}`),MAX(`{key}`) FROM `{db}`.`{t}`"
        )))?
        .ok_or("missing key bounds")?;
        let (min, max) = match bounds {
            (None, None) => return Ok(0),
            (Some(a), Some(b)) => (a.parse::<i128>()?, b.parse::<i128>()?),
            _ => return Err("incomplete key bounds".into()),
        };
        let parts = ranges(min, max, readers.len());
        let counts = distribute(
            &mut readers[..parts.len()],
            parts.len(),
            &self.cancelled,
            |reader, i| {
                let KeyRange { low, high } = parts[i];
                let suffix = format!(" WHERE `{key}` BETWEEN {low} AND {high} ORDER BY `{key}`");
                // No successful range can consume MAX_FILES data files.
                self.stream(reader, t, &table, &suffix, i * MAX_FILES)
            },
        )?;
        Ok(counts.into_iter().sum())
    }

    fn stream(
        &self,
        c: &mut Conn,
        t: &str,
        table: &Table,
        suffix: &str,
        first: usize,
    ) -> Result<usize> {
        let db = self.db;
        let Table {
            list,
            columns,
            check,
            ..
        } = table;
        let insert = format!("INSERT INTO `{t}` ({list}) VALUES (");
        let mut chunk = None;
        let mut count = 0;
        if !check.is_empty() {
            source(c.query_drop("SET character_set_results=binary"))?;
        }
        for row in source(
            table
                .projection
                .rows(c, check, &format!("`{db}`.`{t}`{suffix}")),
        )? {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err("parallel export cancelled".into());
            }
            let row = source(row)?;
            if !check.is_empty()
                && !matches!(&row[columns.len()], Value::Int(1) | Value::UInt(1))
                && !matches!(&row[columns.len()], Value::Bytes(b) if b == b"1")
            {
                return Err(format!("lossy text value or generated result in {t}").into());
            }
            if chunk.is_none() {
                let mut out = self.create(&format!(".{t}.{:05}", first + count / self.rows))?;
                if table.temporal {
                    writeln!(out, "{UTC}")?;
                }
                chunk = Some(out);
            }
            let out = chunk.as_mut().unwrap();
            write!(out, "{insert}")?;
            for (i, &column) in columns.iter().enumerate() {
                if i > 0 {
                    write!(out, ",")?
                }
                literal(out, &row[i], column)?;
            }
            writeln!(out, ");")?;
            count += 1;
            if count % self.rows == 0 {
                finish(chunk.take().unwrap())?;
            }
        }
        if !check.is_empty() {
            source(c.query_drop("SET character_set_results=utf8mb4"))?;
        }
        if let Some(out) = chunk {
            finish(out)?;
        }
        Ok(count)
    }

    fn prepare(c: &mut Conn) -> Result<()> {
        source(c.query_drop("SET NAMES utf8mb4"))?;
        source(c.query_drop(MODE))?;
        source(c.query_drop(UTC))?;
        source(c.query_drop("SET SESSION sql_quote_show_create=1"))?;
        source(c.query_drop(
            "/*!80030 SET SESSION show_gipk_in_create_table_and_information_schema=ON */",
        ))?;
        source(c.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ"))?;
        Ok(())
    }

    fn database_schema(&self, c: &mut Conn) -> Result<()> {
        let db = self.db;
        let (actual, ddl): (String, String) =
            source(c.query_first(format!("SHOW CREATE DATABASE `{db}`")))?
                .ok_or("missing database")?;
        if actual != db {
            return Err("database case mismatch".into());
        }
        if self.foreign && source(c.query_first::<u8, _>(myloader_rs::foreign::VISIBLE))? != Some(1)
        {
            return Err("foreign keys require visible global SELECT and REFERENCES, case-sensitive names and no partial revokes".into());
        }
        if self.foreign {
            let outside: Option<u8> = source(c.exec_first(
                "SELECT EXISTS(SELECT 1 FROM information_schema.key_column_usage
                 WHERE referenced_table_schema IS NOT NULL
                 AND ((BINARY table_schema=?) <> (BINARY referenced_table_schema=?)))",
                (db, db),
            ))?;
            if outside != Some(0) {
                return Err("cross-database foreign key".into());
            }
        }
        self.check_objects(c)?;
        charset::catalog(c, db)?;
        self.schema("-schema-create", &ddl)
    }

    fn check_objects(&self, c: &mut Conn) -> Result<()> {
        let db = self.db;
        let unsupported:Option<u8>=source(c.exec_first("SELECT
            (?=0 AND EXISTS(SELECT 1 FROM information_schema.triggers WHERE BINARY trigger_schema=?)) OR
            EXISTS(SELECT 1 FROM information_schema.routines WHERE BINARY routine_schema=?) OR
            EXISTS(SELECT 1 FROM information_schema.events WHERE BINARY event_schema=?) OR
            (?=0 AND (EXISTS(SELECT 1 FROM information_schema.referential_constraints WHERE BINARY constraint_schema=?)
            OR EXISTS(SELECT 1 FROM information_schema.key_column_usage WHERE BINARY table_schema=? AND referenced_table_name IS NOT NULL)))",(self.triggers as u8,db,db,db,self.foreign as u8,db,db)))?;
        if unsupported != Some(0) {
            return Err("unsupported trigger, routine, event or foreign key".into());
        }
        Ok(())
    }

    fn catalog(&self, c: &mut Conn) -> Result<Vec<String>> {
        self.database_schema(c)?;
        let db = self.db;
        let tables: Vec<(String, String, Option<String>)> = source(c.exec(
            "SELECT table_name,table_type,engine FROM information_schema.tables
             WHERE BINARY table_schema=? ORDER BY BINARY table_name LIMIT 100000",
            (db,),
        ))?;
        if tables.len() >= 100000 {
            return Err("catalog limit exceeded".into());
        }
        let mut names = Vec::new();
        let mut views = Vec::new();
        for (t, kind, engine) in tables {
            if self.views && kind == "VIEW" {
                views.push(t);
                continue;
            }
            if !identifier(&t) || kind != "BASE TABLE" || engine.as_deref() != Some("InnoDB") {
                return Err("unsupported table name, object or engine".into());
            }
            names.push(t);
        }
        if self.views {
            myloader_rs::views::Views::capture(c, db, &views, self.dir, self.objects())?;
        }
        Ok(names)
    }

    fn export(
        &self,
        opts: OptsBuilder,
        threads: usize,
        split: bool,
        capture: Option<Capture>,
    ) -> Result<()> {
        if let Some(timeout) = self.locked {
            return self.export_locked(opts, timeout);
        }
        let mut readers = Vec::new();
        for i in 1..=threads {
            let mut reader = source(Conn::new(opts.clone()))?;
            self.snapshot.prepare(&mut reader, self.db)?;
            Self::prepare(&mut reader)?;
            // Sample once all readers are ready, before either control
            // connection is opened. Keep the reader I/O timeouts unchanged.
            if let Some(guard) = self.guard.as_ref().filter(|_| i == threads) {
                guard.check(opts.clone(), self.db)?;
            }
            readers.push(reader);
        }
        let metadata = if threads == 1 {
            source(readers[0].query_drop(SNAPSHOT))?;
            None
        } else {
            synchronize(opts, &mut readers, capture)?
        };
        let triggers = self
            .triggers
            .then(|| myloader_rs::triggers::capture(&mut readers[0], self.db, self.objects()))
            .transpose()?;
        let tables = self.catalog(&mut readers[0])?;
        let counts = if split {
            tables
                .iter()
                .map(|t| self.split_table(&mut readers, t))
                .collect::<Result<Vec<_>>>()?
        } else if threads == 1 {
            tables
                .iter()
                .map(|t| self.table(&mut readers[0], t))
                .collect::<Result<Vec<_>>>()?
        } else {
            distribute(&mut readers, tables.len(), &self.cancelled, |reader, i| {
                self.table(reader, &tables[i])
            })?
        };
        // Compare inside the source snapshot, before committing or publishing.
        if let Some(set) = triggers.as_ref().filter(|_| self.objects()) {
            set.verify_objects(
                self.dir,
                &mut readers[0],
                self.written.load(Ordering::Relaxed),
            )?;
        } else if self.foreign {
            let keys = Plan::pending_foreign(self.dir)?;
            if self.views {
                myloader_rs::views::Views::read(self.dir, &keys)?;
            }
            let rows: Vec<Option<String>> = source(readers[0].query(keys.query()))?;
            keys.verify(rows.iter().map(|row| row.as_deref().unwrap_or_default()))?;
        }
        for reader in &mut readers {
            source(reader.query_drop("COMMIT"))?;
        }
        self.snapshot.release(&mut readers[0])?;
        drop(readers);
        for (name, count) in tables.iter().zip(counts) {
            println!("{name}: {count} rows");
        }
        if self.objects() {
            std::fs::remove_file(self.dir.join("dump.partial"))?;
            return Ok(());
        }
        if let Some(triggers) = triggers {
            triggers.seal(self.dir, self.written.load(Ordering::Relaxed))?;
            return Ok(());
        }
        Plan::seal_snapshot(
            self.dir,
            self.written.load(Ordering::Relaxed),
            metadata.as_deref(),
        )?;
        Ok(())
    }
}

#[path = "mydumper-rs/position.rs"]
mod position;
use position::Capture;

const SNAPSHOT: &str = "START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY";
const LOCK_BUDGET: Duration = Duration::from_secs(5);

fn parallelism(extra: &[String]) -> Result<(usize, bool)> {
    match extra {
        [] => Ok((1, false)),
        [flag] if flag == "--foreign-keys" || flag == "--views" => Ok((1, false)),
        [flag, n, consent, rest @ ..]
            if flag == "--threads"
                && consent == "--allow-global-read-lock"
                && (rest.is_empty() || matches!(rest, [mode] if mode == "--split-primary-key")) =>
        {
            n.parse()
                .ok()
                .filter(|n| (2..=16).contains(n))
                .map(|n| (n, !rest.is_empty()))
                .ok_or(HELP.into())
        }
        _ if extra.iter().any(|arg| arg == "--foreign-keys") => {
            Err("--foreign-keys requires serial export and follows optional compression".into())
        }
        _ => Err(HELP.into()),
    }
}

fn bounded(opts: OptsBuilder, timeout: Duration) -> OptsBuilder {
    opts.tcp_connect_timeout(Some(timeout))
        .read_timeout(Some(timeout))
        .write_timeout(Some(timeout))
}

// Pre-connect even the watchdog before FTWRL. A socket timeout alone doesn't
// interrupt a server still waiting for tables to flush. Keep the lock session
// alive until the watchdog has finished targeting its connection ID.
fn synchronize(
    opts: OptsBuilder,
    readers: &mut [Conn],
    capture: Option<Capture>,
) -> Result<Option<String>> {
    let opts = bounded(opts, LOCK_BUDGET);
    let mut owner = source(Conn::new(opts.clone()))?;
    let mut watchdog = source(Conn::new(opts))?;
    source(owner.query_drop("SET SESSION lock_wait_timeout=3, SESSION wait_timeout=6"))?;
    let id = owner.connection_id();
    let (done, signal) = mpsc::channel();
    thread::scope(|scope| {
        let deadline = Instant::now() + LOCK_BUDGET;
        let timer = scope.spawn(move || {
            if signal
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_err()
            {
                let _ = watchdog.query_drop(format!("KILL CONNECTION {id}"));
                return Err("snapshot synchronization aborted or timed out");
            }
            Ok(())
        });
        let result = (|| -> Result<Option<String>> {
            source(owner.query_drop("FLUSH TABLES WITH READ LOCK"))?;
            for reader in readers {
                if Instant::now() >= deadline {
                    return Err("snapshot synchronization timed out".into());
                }
                source(reader.query_drop(SNAPSHOT))?;
            }
            let metadata = capture.map(|mode| mode.read(&mut owner)).transpose()?;
            // A lost lock session invalidates the whole boundary. No reconnect.
            source(owner.query_drop("UNLOCK TABLES"))?;
            if Instant::now() >= deadline {
                return Err("snapshot synchronization timed out".into());
            }
            Ok(metadata)
        })();
        if result.is_ok() {
            let _ = done.send(());
        }
        drop(done);
        let status = timer.join().map_err(|_| "snapshot watchdog failed")?;
        let metadata = result?;
        status?;
        Ok(metadata)
    })
}

// One reader per worker. Only indices are queued, and results are replayed
// in catalog order after every worker has returned its connection.
fn distribute<C: Send>(
    readers: &mut [C],
    count: usize,
    cancelled: &AtomicBool,
    work: impl Fn(&mut C, usize) -> Result<usize> + Sync,
) -> Result<Vec<usize>> {
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        let mut handles = Vec::new();
        for reader in readers {
            handles.push(scope.spawn(|| -> Result<_> {
                let mut results = Vec::new();
                while !cancelled.load(Ordering::Relaxed) {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= count {
                        break;
                    }
                    match work(reader, i) {
                        Ok(rows) => results.push((i, rows)),
                        Err(e) => {
                            cancelled.store(true, Ordering::Relaxed);
                            return Err(e);
                        }
                    }
                }
                Ok(results)
            }));
        }
        let mut counts = vec![0; count];
        for handle in handles {
            for (i, rows) in handle.join().map_err(|_| "reader panicked")?? {
                counts[i] = rows;
            }
        }
        Ok(counts)
    })
}

fn literal(out: &mut impl Write, value: &Value, column: Column) -> Result<()> {
    match (column, value) {
        (_, Value::NULL) => write!(out, "NULL")?,
        (Column::Native(field), v) if field.exact() => {
            let token = field
                .token(v)
                .filter(|s| field.accepts(s))
                .ok_or("non-reversible native value")?;
            out.write_all(token.as_bytes())?;
        }
        (Column::Native(field), Value::Bytes(bytes)) => {
            if !field.valid(bytes) {
                return Err(format!("invalid {field:?} wire value").into());
            }
            match field {
                Native::Float | Native::Double | Native::Set(_) | Native::Enum(_) => unreachable!(),
                Native::Year => out.write_all(bytes)?,
                Native::Bit(_) => write!(out, "X'{}'", hex::encode(bytes))?,
                Native::Json => write!(out, "_utf8mb4 X'{}'", hex::encode(bytes))?,
            }
        }
        (Column::Temporal(ty), Value::Bytes(bytes)) => {
            let text = std::str::from_utf8(bytes)?;
            if !ty.valid(text) {
                return Err("invalid temporal value".into());
            }
            write!(out, "'{text}'")?;
        }
        (Column::Spatial(field), Value::Bytes(bytes)) => {
            if !field.valid(bytes) {
                return Err("invalid spatial wire value or unsupported SRID".into());
            }
            write!(out, "X'{}'", hex::encode(bytes))?
        }
        (Column::Text | Column::Bytes, Value::Bytes(bytes)) => {
            write!(out, "X'{}'", hex::encode(bytes))?
        }
        (Column::Numeric, Value::Bytes(bytes))
            if !bytes.is_empty()
                && bytes
                    .iter()
                    .all(|v| v.is_ascii_digit() || matches!(v, b'-' | b'.')) =>
        {
            out.write_all(bytes)?
        }
        _ => return Err("unexpected MySQL value".into()),
    }
    Ok(())
}

fn finish(out: BufWriter<Stream<File>>) -> Result<()> {
    Stream::finish(out)?.sync_all()?;
    Ok(())
}

#[path = "mydumper-rs/selection.rs"]
mod selection;

fn run(args: &[String]) -> Result<()> {
    let (args, snapshot) = Snapshot::parse(args);
    if matches!(args,[s] if s=="--help"||s=="-h") {
        println!("{HELP}\nFor serial InnoDB integer tables with optional foreign keys, views and row triggers append --objects after optional compression.\nFor serial staged export append --views (includes foreign keys).\nAppend --snapshot-position local|replica only with --threads and --allow-global-read-lock.");
        return Ok(());
    }
    let [dir, d, db, rest @ ..] = args else {
        return Err(HELP.into());
    };
    if dir.starts_with('-') {
        return Err(HELP.into());
    }
    let (selection, db, rest) = match d.as_str() {
        "--database" if database(db) => (None, db.as_str(), rest),
        "--databases" if snapshot == Snapshot::BackupLock => {
            let (selection, tail) = selection::Selection::parse(db, rest)?;
            let first = selection.first();
            (Some(selection), first, tail)
        }
        "--databases" => return Err(selection::HELP.into()),
        _ => return Err(HELP.into()),
    };
    let (connection, rest) = myloader_rs::connection::Connection::parse(rest)?;
    let [r, rows, extra @ ..] = rest else {
        return Err(HELP.into());
    };
    if r != "--rows-per-file" {
        return Err(HELP.into());
    }
    let rows = rows
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or("invalid rows per file")?;
    let triggers = extra == ["--triggers"];
    let (extra, guard) = guard::Guard::parse(if triggers { &[] } else { extra })?;
    let (compression, extra) = match extra {
        [flag, mode, rest @ ..] if flag == "--compress" => {
            let compression = match mode.as_str() {
                "gzip" => Compression::Gzip,
                "zstd" => Compression::Zstd,
                _ => return Err(HELP.into()),
            };
            (compression, rest)
        }
        _ => (Compression::Plain, extra),
    };
    if selection.is_some() && (triggers || guard.is_some() || !extra.is_empty()) {
        return Err(selection::HELP.into());
    }
    let (extra, capture) = Capture::parse(extra)?;
    let (locked, extra) = locked::parse(extra)?;
    let objects = extra == ["--objects"];
    let triggers = triggers || objects;
    let (threads, split) = parallelism(if objects { &[] } else { extra })?;
    if capture.is_some() && threads == 1 {
        return Err("snapshot position requires --threads 2..16 --allow-global-read-lock".into());
    }
    let dir = Path::new(dir);
    if guard.is_some() && threads == 1 {
        return Err("long query guard requires --threads 2..16 --allow-global-read-lock".into());
    }
    let mut builder = DirBuilder::new();
    if snapshot != Snapshot::Default && threads != 1 {
        return Err("explicit single-session snapshot cannot use parallel readers".into());
    }
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    File::create_new(dir.join("dump.partial"))?;
    let opts = connection.native("MYDUMPER")?;
    let opts = if threads > 1 {
        bounded(opts, Duration::from_secs(30))
    } else {
        opts
    };
    let dump = Dump {
        triggers,
        guard,
        dir,
        db,
        rows,
        locked,
        compression,
        foreign: objects || extra == ["--foreign-keys"] || extra == ["--views"],
        views: objects || extra == ["--views"],
        written: AtomicUsize::new(0),
        cancelled: AtomicBool::new(false),
        snapshot,
        selected: selection.is_some(),
    };
    match selection {
        Some(selection) => selection.export(dump, opts),
        None => dump.export(opts, threads, split, capture),
    }
}

fn main() -> ExitCode {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if matches!(args.as_slice(), [s] if s == "--help" || s == "-h") {
        println!("{}\n{}", locked::HELP, selection::HELP);
    }
    match run(&args) {
        Ok(()) if matches!(args.as_slice(), [s] if s == "--help" || s == "-h") => {
            println!("{}\n{}", snapshot::HELP, guard::USAGE);
            ExitCode::SUCCESS
        }
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_requires_explicit_bounded_parallelism() {
        assert_eq!(parallelism(&[]).unwrap(), (1, false));
        let parse =
            |s: &str| parallelism(&s.split_whitespace().map(String::from).collect::<Vec<_>>());
        for args in [
            "--threads 2",
            "--split-primary-key",
            "--threads 2 --split-primary-key",
            "--threads 2 --allow-global-read-lock --split-primary-key --split-primary-key",
            "--allow-global-read-lock",
            "--threads 1 --allow-global-read-lock",
            "--threads 17 --allow-global-read-lock",
        ] {
            assert!(parse(args).is_err());
        }
        assert_eq!(
            parse("--threads 16 --allow-global-read-lock").unwrap(),
            (16, false)
        );
        assert_eq!(
            parse("--threads 2 --allow-global-read-lock --split-primary-key").unwrap(),
            (2, true)
        );
    }

    #[test]
    fn integer_ranges_are_bounded_and_adjacent() {
        for (low, high) in [
            (i64::MIN as i128, i64::MAX as i128),
            (0, u64::MAX as i128),
            (u64::MAX as i128, u64::MAX as i128),
            (-7, -1),
            (-1, 1),
            (0, 0),
            (2, 36),
        ] {
            for n in 2..=16 {
                let parts = ranges(low, high, n);
                assert_eq!(parts.len() as i128, (high - low + 1).min(n as i128));
                assert_eq!(parts.first().unwrap().low, low);
                assert_eq!(parts.last().unwrap().high, high);
                assert!(parts.iter().all(|p| p.low <= p.high));
                assert!(parts.windows(2).all(|w| w[0].high + 1 == w[1].low));
            }
        }
    }

    #[test]
    fn workers_overlap_and_preserve_catalog_order() {
        let barrier = std::sync::Barrier::new(2);
        let mut readers = [0; 2];
        let result = distribute(&mut readers, 50, &AtomicBool::new(false), |calls, i| {
            *calls += 1;
            if i < 2 {
                barrier.wait();
            }
            Ok(100 - i)
        })
        .unwrap();
        assert_eq!(readers.iter().sum::<usize>(), 50);
        assert_eq!(result, (51..=100).rev().collect::<Vec<_>>());
    }

    #[test]
    fn failure_stops_dispatch() {
        let cancelled = AtomicBool::new(false);
        let mut readers = [0; 2];
        assert!(distribute(&mut readers, 50, &cancelled, |calls, _| {
            *calls += 1;
            Err("failed".into())
        })
        .is_err());
        assert!(cancelled.load(Ordering::Relaxed));
        assert!(readers.iter().sum::<usize>() <= 2);
    }
}
