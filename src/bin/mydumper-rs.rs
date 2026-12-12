use myloader_rs::{database, identifier, Plan, MAX_FILES};
use mysql::{prelude::Queryable, Conn, OptsBuilder, Value};
use std::{
    env,
    fs::{DirBuilder, File},
    io::{BufWriter, Write},
    path::Path,
    process::ExitCode,
};

const HELP: &str = "Usage: mydumper-rs DIRECTORY --database DB --port PORT --rows-per-file N
Reads MYDUMPER_USER and MYDUMPER_PASSWORD from the environment. Trusted loopback MySQL 8 only.";
const MODE: &str = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// Never forward driver diagnostics (which can include SQL or account details).
fn source<T>(result: mysql::Result<T>) -> Result<T> {
    result.map_err(|_| "MySQL source operation failed".into())
}

struct Dump<'a> {
    dir: &'a Path,
    db: &'a str,
    rows: usize,
    written: usize,
}

impl Dump<'_> {
    fn create(&mut self, stem: &str) -> Result<BufWriter<File>> {
        if self.written >= MAX_FILES {
            return Err("too many SQL files".into());
        }
        let mut out = BufWriter::new(File::create_new(
            self.dir.join(format!("{}{stem}.native.sql", self.db)),
        )?);
        self.written += 1;
        writeln!(out, "{MODE}")?;
        Ok(out)
    }

    fn schema(&mut self, stem: &str, ddl: &str) -> Result<()> {
        let mut out = self.create(stem)?;
        writeln!(out, "{ddl};")?;
        finish(out)
    }

    fn table(&mut self, c: &mut Conn, t: &str) -> Result<()> {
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
        println!("{t}: {count} rows");
        Ok(())
    }

    fn export(&mut self, c: &mut Conn) -> Result<()> {
        let db = self.db;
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
        source(c.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY"))?;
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
        for (t, kind, engine) in tables {
            if !identifier(&t) || kind != "BASE TABLE" || engine.as_deref() != Some("InnoDB") {
                return Err("unsupported table name, object or engine".into());
            }
            self.table(c, &t)?;
        }
        source(c.query_drop("COMMIT"))?;
        Plan::seal(self.dir, self.written)?;
        Ok(())
    }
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
    let [dir, d, db, p, port, r, rows] = args else {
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
    Dump {
        dir,
        db,
        rows,
        written: 0,
    }
    .export(&mut source(Conn::new(opts))?)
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
