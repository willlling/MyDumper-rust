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

const HELP: &str = "Usage: mydumper-rs DIRECTORY --database DB --port PORT --rows-per-file N [--threads 2..16 --allow-global-read-lock]
Reads MYDUMPER_USER and MYDUMPER_PASSWORD from the environment. Trusted loopback MySQL 8 only.";
const MODE: &str = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

// Never forward driver diagnostics (which can include SQL or account details).
fn source<T>(result: mysql::Result<T>) -> Result<T> {
    result.map_err(|_| "MySQL source operation failed".into())
}

struct Dump<'a> {
    dir: &'a Path,
    db: &'a str,
    rows: usize,
    written: AtomicUsize,
    cancelled: AtomicBool,
}

impl Dump<'_> {
    fn create(&self, stem: &str) -> Result<BufWriter<File>> {
        if self.written.fetch_add(1, Ordering::Relaxed) >= MAX_FILES {
            return Err("too many SQL files".into());
        }
        let mut out = BufWriter::new(File::create_new(
            self.dir.join(format!("{}{stem}.native.sql", self.db)),
        )?);
        writeln!(out, "{MODE}")?;
        Ok(out)
    }

    fn schema(&self, stem: &str, ddl: &str) -> Result<()> {
        let mut out = self.create(stem)?;
        writeln!(out, "{ddl};")?;
        finish(out)
    }

    fn table(&self, c: &mut Conn, t: &str) -> Result<usize> {
        let db = self.db;
        let (_, ddl): (String, String) =
            source(c.query_first(format!("SHOW CREATE TABLE `{db}`.`{t}`")))?
                .ok_or("missing table")?;
        self.schema(&format!(".{t}-schema"), &ddl)?;
        let columns: Vec<(String, String, Option<String>, String)> = source(c.exec(
            "SELECT column_name,data_type,character_set_name,extra FROM information_schema.columns
             WHERE BINARY table_schema=? AND BINARY table_name=? ORDER BY ordinal_position",
            (db, t),
        ))?;
        if columns.is_empty() {
            return Err("missing columns".into());
        }
        let mut numeric = Vec::new();
        let mut names = Vec::new();
        for (name, kind, charset, extra) in columns {
            if !identifier(&name) || !matches!(extra.as_str(), "" | "auto_increment") {
                return Err(format!("unsupported column in {t}").into());
            }
            names.push(format!("`{name}`"));
            numeric.push(match kind.as_str() {
                "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "decimal" => true,
                "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => false,
                "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext"
                    if charset.as_deref() == Some("utf8mb4") =>
                {
                    false
                }
                _ => return Err(format!("unsupported type or charset in {t}").into()),
            });
        }
        let list = names.join(",");
        let insert = format!("INSERT INTO `{t}` ({list}) VALUES (");
        let mut chunk = None;
        let mut count = 0;
        // Text protocol returns exact decimal/integer bytes, including unsigned BIGINT.
        for row in source(c.query_iter(format!("SELECT {list} FROM `{db}`.`{t}`")))? {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err("parallel export cancelled".into());
            }
            let row = source(row)?;
            if chunk.is_none() {
                chunk = Some(self.create(&format!(".{t}.{:05}", count / self.rows))?);
            }
            let out = chunk.as_mut().unwrap();
            write!(out, "{insert}")?;
            for (i, &number) in numeric.iter().enumerate() {
                if i > 0 {
                    write!(out, ",")?
                }
                literal(out, &row[i], number)?;
            }
            writeln!(out, ");")?;
            count += 1;
            if count % self.rows == 0 {
                finish(chunk.take().unwrap())?;
            }
        }
        if let Some(out) = chunk {
            finish(out)?;
        }
        Ok(count)
    }

    fn prepare(c: &mut Conn) -> Result<()> {
        let version: String =
            source(c.query_first("SELECT VERSION()"))?.ok_or("missing version")?;
        if !version.starts_with("8.") {
            return Err("requires MySQL 8".into());
        }
        // Require direct grants so metadata filtering cannot silently hide objects.
        let grants: Option<u64> = source(c.query_first(
            "SELECT COUNT(DISTINCT privilege_type)
          FROM information_schema.user_privileges
          WHERE REPLACE(grantee, CHAR(39), '')=CURRENT_USER()
          AND privilege_type IN ('SELECT','TRIGGER','EVENT')",
        ))?;
        if grants != Some(3) {
            return Err("requires direct global SELECT, TRIGGER and EVENT privileges".into());
        }
        source(c.query_drop("SET NAMES utf8mb4"))?;
        source(c.query_drop(MODE))?;
        source(c.query_drop("SET SESSION sql_quote_show_create=1"))?;
        source(c.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ"))?;
        Ok(())
    }

    fn catalog(&self, c: &mut Conn) -> Result<Vec<String>> {
        let db = self.db;
        let (actual, ddl): (String, String) =
            source(c.query_first(format!("SHOW CREATE DATABASE `{db}`")))?
                .ok_or("missing database")?;
        if actual != db {
            return Err("database case mismatch".into());
        }
        let unsupported:Option<u8>=source(c.exec_first("SELECT
            EXISTS(SELECT 1 FROM information_schema.triggers WHERE BINARY trigger_schema=?) OR
            EXISTS(SELECT 1 FROM information_schema.routines WHERE BINARY routine_schema=?) OR
            EXISTS(SELECT 1 FROM information_schema.events WHERE BINARY event_schema=?) OR
            EXISTS(SELECT 1 FROM information_schema.referential_constraints WHERE BINARY constraint_schema=?)",(db,db,db,db)))?;
        if unsupported != Some(0) {
            return Err("unsupported trigger, routine, event or foreign key".into());
        }
        self.schema("-schema-create", &ddl)?;
        let tables: Vec<(String, String, Option<String>)> = source(c.exec(
            "SELECT table_name,table_type,engine FROM information_schema.tables
             WHERE BINARY table_schema=? ORDER BY BINARY table_name LIMIT 100000",
            (db,),
        ))?;
        let mut names = Vec::new();
        for (t, kind, engine) in tables {
            if !identifier(&t) || kind != "BASE TABLE" || engine.as_deref() != Some("InnoDB") {
                return Err("unsupported table name, object or engine".into());
            }
            names.push(t);
        }
        Ok(names)
    }

    fn export(&self, opts: OptsBuilder, threads: usize) -> Result<()> {
        let mut readers = Vec::new();
        for _ in 0..threads {
            let mut reader = source(Conn::new(opts.clone()))?;
            Self::prepare(&mut reader)?;
            readers.push(reader);
        }
        if threads == 1 {
            source(readers[0].query_drop(SNAPSHOT))?;
        } else {
            synchronize(opts, &mut readers)?;
        }
        let tables = self.catalog(&mut readers[0])?;
        let counts = if threads == 1 {
            tables
                .iter()
                .map(|t| self.table(&mut readers[0], t))
                .collect::<Result<Vec<_>>>()?
        } else {
            distribute(&mut readers, tables.len(), &self.cancelled, |reader, i| {
                self.table(reader, &tables[i])
            })?
        };
        for reader in &mut readers {
            source(reader.query_drop("COMMIT"))?;
        }
        drop(readers);
        for (name, count) in tables.iter().zip(counts) {
            println!("{name}: {count} rows");
        }
        Plan::seal(self.dir, self.written.load(Ordering::Relaxed))?;
        Ok(())
    }
}

const SNAPSHOT: &str = "START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY";
const LOCK_BUDGET: Duration = Duration::from_secs(5);

fn parallelism(extra: &[String]) -> Result<usize> {
    match extra {
        [] => Ok(1),
        [flag, n, consent] if flag == "--threads" && consent == "--allow-global-read-lock" => n
            .parse()
            .ok()
            .filter(|n| (2..=16).contains(n))
            .ok_or(HELP.into()),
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
fn synchronize(opts: OptsBuilder, readers: &mut [Conn]) -> Result<()> {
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
        let result = (|| -> Result<()> {
            source(owner.query_drop("FLUSH TABLES WITH READ LOCK"))?;
            for reader in readers {
                if Instant::now() >= deadline {
                    return Err("snapshot synchronization timed out".into());
                }
                source(reader.query_drop(SNAPSHOT))?;
            }
            // A lost lock session invalidates the whole boundary. No reconnect.
            source(owner.query_drop("UNLOCK TABLES"))?;
            if Instant::now() >= deadline {
                return Err("snapshot synchronization timed out".into());
            }
            Ok(())
        })();
        if result.is_ok() {
            let _ = done.send(());
        }
        drop(done);
        let status = timer.join().map_err(|_| "snapshot watchdog failed")?;
        result?;
        status?;
        Ok(())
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

fn literal(out: &mut impl Write, value: &Value, number: bool) -> Result<()> {
    match value {
        Value::NULL => write!(out, "NULL")?,
        Value::Bytes(bytes) if !number => write!(out, "X'{}'", hex::encode(bytes))?,
        Value::Bytes(bytes)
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

fn finish(mut out: BufWriter<File>) -> Result<()> {
    out.flush()?;
    out.get_ref().sync_all()?;
    Ok(())
}

fn run(args: &[String]) -> Result<()> {
    if matches!(args,[s] if s=="--help"||s=="-h") {
        println!("{HELP}");
        return Ok(());
    }
    let [dir, d, db, p, port, r, rows, extra @ ..] = args else {
        return Err(HELP.into());
    };
    if dir.starts_with('-')
        || d != "--database"
        || !database(db)
        || p != "--port"
        || r != "--rows-per-file"
    {
        return Err(HELP.into());
    }
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or("invalid port")?;
    let rows = rows
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or("invalid rows per file")?;
    let threads = parallelism(extra)?;
    let dir = Path::new(dir);
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    File::create_new(dir.join("dump.partial"))?;
    let opts = OptsBuilder::new()
        .ip_or_hostname(Some("127.0.0.1"))
        .tcp_port(port)
        .prefer_socket(false)
        .user(Some(
            env::var("MYDUMPER_USER").map_err(|_| "missing MYDUMPER_USER")?,
        ))
        .pass(Some(
            env::var("MYDUMPER_PASSWORD").map_err(|_| "missing MYDUMPER_PASSWORD")?,
        ));
    let opts = if threads > 1 {
        bounded(opts, Duration::from_secs(30))
    } else {
        opts
    };
    Dump {
        dir,
        db,
        rows,
        written: AtomicUsize::new(0),
        cancelled: AtomicBool::new(false),
    }
    .export(opts, threads)
}

fn main() -> ExitCode {
    match run(&env::args().skip(1).collect::<Vec<_>>()) {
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
        assert_eq!(parallelism(&[]).unwrap(), 1);
        let parse =
            |s: &str| parallelism(&s.split_whitespace().map(String::from).collect::<Vec<_>>());
        for args in [
            "--threads 2",
            "--allow-global-read-lock",
            "--threads 1 --allow-global-read-lock",
            "--threads 17 --allow-global-read-lock",
        ] {
            assert!(parse(args).is_err());
        }
        assert_eq!(parse("--threads 16 --allow-global-read-lock").unwrap(), 16);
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
