//! Serial native restore. One unpooled session owns both the advisory lock
//! and every transaction. Losing it always terminates this invocation.
use myloader_rs::{identifier, Plan};
use mysql::{prelude::Queryable, Conn, OptsBuilder, TxOpts};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, env, fs, io::Write, path::Path};

mod temporal;
use temporal::{Layout, EXPLICIT, UTC};

const STATE: &str = "_myloader_rs_v1";
const MODE: &str = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';";
const LEDGER: &str = "CREATE TABLE _myloader_rs_v1.chunks (
 seq INT UNSIGNED PRIMARY KEY, name VARBINARY(255) NOT NULL UNIQUE,
 digest BINARY(64) NOT NULL, n BIGINT UNSIGNED NOT NULL
) ENGINE=InnoDB";

type Result<T> = std::result::Result<T, String>;
fn sql<T>(r: mysql::Result<T>) -> Result<T> {
    r.map_err(|_| "MySQL operation failed; check target and privileges before resuming".into())
}
fn hash(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}

struct Backup<'a> {
    dir: &'a Path,
    db: &'a str,
    files: BTreeMap<&'a str, &'a str>,
    manifest: String,
    chunks: Vec<&'a str>,
}

impl<'a> Backup<'a> {
    fn new(dir: &'a Path, plan: &'a Plan) -> Result<Self> {
        let manifest = plan
            .verified_manifest()
            .ok_or("resume requires a native dump")?;
        // Only the canonical bytes rebuilt by Plan::scan, never external paths.
        let files: BTreeMap<_, _> = std::str::from_utf8(manifest)
            .unwrap()
            .lines()
            .skip(1)
            .filter_map(|line| {
                let mut parts = line.split(' ');
                let digest = parts.next()?;
                Some((parts.nth(1)?, digest))
            })
            .collect();
        if files.keys().any(|name| !name.ends_with(".native.sql")) {
            return Err("resume requires uncompressed native files".into());
        }
        let mut databases = plan.schemas().filter(|(_, db)| db.is_none());
        let db = databases.next().unwrap().0.split('-').next().unwrap();
        if databases.next().is_some() || db.eq_ignore_ascii_case(STATE) {
            return Err("requires one non-reserved database".into());
        }
        Ok(Self {
            dir,
            db,
            files,
            manifest: hash(manifest),
            chunks: plan
                .tables()
                .into_iter()
                .flat_map(|(_, files)| files)
                .collect(),
        })
    }

    fn read(&self, name: &str) -> Result<String> {
        let bytes = fs::read(self.dir.join(name)).map_err(|e| e.to_string())?;
        if hash(&bytes) != self.files[name] {
            return Err(format!("input changed: {name}"));
        }
        let text = String::from_utf8(bytes).map_err(|_| "invalid native UTF-8")?;
        if text.len() <= MODE.len() + 3
            || !text.starts_with(&format!("{MODE}\n"))
            || !text.ends_with(";\n")
        {
            return Err(format!("invalid native framing: {name}"));
        }
        Ok(text)
    }

    // Validate every file before connecting. At execution read() binds each
    // file to these exact bytes again, including all session directives.
    fn preflight(&self, plan: &Plan) -> Result<()> {
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for &name in &self.chunks {
            groups
                .entry(name.split('.').nth(1).unwrap())
                .or_default()
                .push(name);
        }
        let db = self.db;
        for (name, schema) in plan.schemas() {
            let text = self.read(name)?;
            let body = &text[MODE.len() + 1..text.len() - 2];
            let header = format!("{UTC}\n{EXPLICIT}\n");
            let ddl = body.strip_prefix(&header).unwrap_or(body);
            let prefix = match schema {
                None if ddl == body => format!("CREATE DATABASE `{db}` "),
                None => return Err("unexpected database header".into()),
                Some(_) => {
                    let t = name.split_once('.').unwrap().1.split('-').next().unwrap();
                    format!("CREATE TABLE `{t}` (\n")
                }
            };
            if !ddl.starts_with(&prefix)
                || ddl.contains(';')
                || (schema.is_some() && !ddl.contains("\n) ENGINE=InnoDB "))
            {
                return Err(format!("unsupported native DDL: {name}"));
            }
            if schema.is_some() {
                let table = name.split_once('.').unwrap().1.split('-').next().unwrap();
                let layout = Layout::parse(table, ddl)
                    .ok_or_else(|| format!("invalid native columns: {name}"))?;
                if layout.temporal != (ddl != body) {
                    return Err(format!("invalid UTC schema header: {name}"));
                }
                for chunk in groups.remove(table).unwrap_or_default() {
                    let text = self.read(chunk)?;
                    let mut lines = text[MODE.len() + 1..].split_terminator('\n').peekable();
                    if layout.temporal && lines.next() != Some(UTC) {
                        return Err(format!("invalid UTC chunk header: {chunk}"));
                    }
                    if lines.peek().is_none()
                        || !lines.all(|line| {
                            if layout.temporal {
                                layout.row(line)
                            } else {
                                insert(line, table)
                            }
                        })
                    {
                        return Err(format!("invalid native row: {chunk}"));
                    }
                }
            }
        }
        Ok(())
    }

    fn initialize(&self, c: &mut Conn, plan: &Plan) -> Result<()> {
        let db = self.db;
        for (name, schema) in plan.schemas() {
            let text = self.read(name)?;
            let body = &text[MODE.len() + 1..text.len() - 2];
            let ddl = body
                .strip_prefix(&format!("{UTC}\n{EXPLICIT}\n"))
                .unwrap_or(body);
            // Single prepared SHOW CREATE output from the trusted exporter.
            sql(c.exec_drop(ddl, ()))?;
            if schema.is_none() {
                sql(c.query_drop(format!("USE `{db}`")))?;
            }
        }
        sql(c.query_drop("CREATE DATABASE _myloader_rs_v1"))?;
        sql(c.query_drop(LEDGER))
    }

    fn apply(&self, c: &mut Conn, index: usize) -> Result<()> {
        let name = self.chunks[index];
        let text = self.read(name)?;
        let body = &text[MODE.len() + 1..];
        let rows = body.strip_prefix(&format!("{UTC}\n")).unwrap_or(body);
        let mut tx = sql(c.start_transaction(TxOpts::default()))?;
        let mut n = 0u64;
        for line in rows.split_terminator('\n') {
            sql(tx.query_drop(line))?;
            if tx.affected_rows() != 1 || tx.warnings() != 0 {
                return Err(format!("unexpected INSERT result: {name}"));
            }
            n += 1;
        }
        if n == 0 {
            return Err(format!("empty chunk: {name}"));
        }
        sql(tx.exec_drop(
            "INSERT INTO _myloader_rs_v1.chunks VALUES (?,?,?,?)",
            (index + 1, name, self.files[name], n),
        ))?;
        tx.commit()
            .map_err(|_| format!("unknown commit outcome for {name}; use --resume"))?;
        println!("committed {name} ({n} rows)");
        Ok(())
    }
}

fn literal(s: &str) -> bool {
    if s == "NULL" {
        return true;
    }
    if let Some(h) = s.strip_prefix("X'").and_then(|v| v.strip_suffix('\'')) {
        return h.len() % 2 == 0 && h.bytes().all(|b| b.is_ascii_hexdigit());
    }
    let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    let v = s.strip_prefix('-').unwrap_or(s);
    v.split_once('.')
        .map_or_else(|| digits(v), |(a, b)| digits(a) && digits(b))
}

fn insert(line: &str, t: &str) -> bool {
    let Some((cols, values)) = line
        .strip_prefix(&format!("INSERT INTO `{t}` (`"))
        .and_then(|v| v.strip_suffix(");"))
        .and_then(|v| v.split_once("`) VALUES ("))
    else {
        return false;
    };
    cols.split("`,`").all(identifier)
        && values.split(',').all(literal)
        && cols.split(',').count() == values.split(',').count()
}

// InnoDB advances this counter on inserts and even on rollback.
fn stable_ddl(ddl: &str) -> String {
    if let Some((head, tail)) = ddl.split_once("\n) ENGINE=InnoDB AUTO_INCREMENT=") {
        if let Some((number, options)) = tail.split_once(' ') {
            if number.bytes().all(|b| b.is_ascii_digit()) {
                return format!("{head}\n) ENGINE=InnoDB {options}");
            }
        }
    }
    ddl.to_owned()
}

fn databases(c: &mut Conn) -> Result<Vec<String>> {
    sql(c.query(
        "SELECT schema_name FROM information_schema.schemata
        WHERE schema_name NOT IN ('sys','mysql','information_schema','performance_schema')
        ORDER BY BINARY schema_name",
    ))
}

fn fingerprint(c: &mut Conn, b: &Backup, plan: &Plan, uuid: &str) -> Result<String> {
    let mut expected = vec![STATE, b.db];
    expected.sort();
    if databases(c)? != expected {
        return Err("target database mismatch".into());
    }
    let mut tables = vec![(STATE, "chunks")];
    for (name, db) in plan.schemas() {
        if let Some(db) = db {
            tables.push((
                db,
                name.split_once('.').unwrap().1.split('-').next().unwrap(),
            ));
        }
    }
    tables.sort();
    let actual: Vec<(String, String, Option<String>)> = sql(c.query(
        "SELECT table_schema,table_name,engine FROM information_schema.tables
        WHERE table_schema NOT IN ('sys','mysql','information_schema','performance_schema')
        ORDER BY BINARY table_schema,BINARY table_name",
    ))?;
    if actual.len() != tables.len()
        || actual
            .iter()
            .zip(&tables)
            .any(|((db, t, e), (d, n))| db != d || t != n || e.as_deref() != Some("InnoDB"))
    {
        return Err("target table or engine mismatch".into());
    }
    if sql(c.query_first::<u64, _>(
        "SELECT COUNT(*) FROM information_schema.triggers
         WHERE trigger_schema NOT IN ('sys','mysql','information_schema','performance_schema')",
    ))? != Some(0)
    {
        return Err("unexpected trigger".into());
    }
    let mut h = Sha256::new();
    h.update(format!("v1 {uuid} {}\0", b.manifest));
    for db in expected {
        let (_, ddl): (String, String) =
            sql(c.query_first(format!("SHOW CREATE DATABASE `{db}`")))?
                .ok_or("missing database")?;
        h.update(ddl);
        h.update([0]);
    }
    for (db, t) in tables {
        let (_, ddl): (String, String) =
            sql(c.query_first(format!("SHOW CREATE TABLE `{db}`.`{t}`")))?
                .ok_or("missing table")?;
        h.update(stable_ddl(&ddl));
        h.update([0]);
    }
    Ok(hex::encode(h.finalize()))
}

fn validate(c: &mut Conn, b: &Backup, plan: &Plan, receipt: &Path, binding: &str) -> Result<usize> {
    let rows: Vec<(u64, String, String, u64)> =
        sql(c.query("SELECT seq,name,digest,n FROM _myloader_rs_v1.chunks ORDER BY seq"))?;
    let Some(((0, task, digest, 0), progress)) = rows.split_first() else {
        return Err("missing ready marker".into());
    };
    let local = fs::read(receipt).map_err(|e| e.to_string())?;
    if digest != binding || local != format!("myloader-rs v1 {task} {binding}\n").as_bytes() {
        return Err("task, UUID, manifest or schema mismatch".into());
    }
    let mut counts = BTreeMap::new();
    for (i, (seq, name, digest, n)) in progress.iter().enumerate() {
        if *seq != i as u64 + 1
            || b.chunks.get(i) != Some(&name.as_str())
            || *digest != b.files[name.as_str()]
            || *n == 0
        {
            return Err("invalid ledger prefix".into());
        }
        let count = counts
            .entry(name.split('.').nth(1).unwrap())
            .or_insert(0u64);
        *count = count.checked_add(*n).ok_or("invalid ledger count")?;
    }
    for (name, db) in plan.schemas() {
        if let Some(db) = db {
            let t = name.split_once('.').unwrap().1.split('-').next().unwrap();
            if sql(c.query_first::<u64, _>(format!("SELECT COUNT(*) FROM `{db}`.`{t}`")))?
                != Some(*counts.get(t).unwrap_or(&0))
            {
                return Err(format!("target row count mismatch: {t}"));
            }
        }
    }
    Ok(progress.len())
}

pub fn restore(dir: &Path, port: u16, receipt: &Path, resume: bool) -> Result<()> {
    let plan = Plan::scan(dir)?;
    let b = Backup::new(dir, &plan)?;
    b.preflight(&plan)
        .map_err(|e| format!("native preflight: {e}"))?;
    let opts = OptsBuilder::new()
        .ip_or_hostname(Some("127.0.0.1"))
        .tcp_port(port)
        .prefer_socket(false)
        .user(Some(
            env::var("MYLOADER_USER").map_err(|_| "missing MYLOADER_USER")?,
        ))
        .pass(Some(
            env::var("MYLOADER_PASSWORD").map_err(|_| "missing MYLOADER_PASSWORD")?,
        ));
    let mut c = sql(Conn::new(opts))?;
    let (version, uuid): (String, String) =
        sql(c.query_first("SELECT VERSION(),@@server_uuid"))?.ok_or("missing server identity")?;
    if !version.starts_with("8.") || uuid.is_empty() {
        return Err("requires MySQL 8".into());
    }
    if sql(c.query_first::<u8, _>("SELECT GET_LOCK('myloader-rs.restore',0)"))? != Some(1) {
        return Err("restore lock unavailable".into());
    }
    if sql(c.query_first::<u64, _>(
        "SELECT EXISTS(SELECT 1 FROM information_schema.user_privileges
        WHERE REPLACE(grantee, CHAR(39), '')=CURRENT_USER()
        AND privilege_type IN ('SHOW DATABASES','SELECT'))",
    ))? != Some(1)
    {
        return Err("requires direct SHOW DATABASES or global SELECT for target inventory".into());
    }
    sql(c.query_drop("SET SESSION autocommit=1, completion_type=0, sql_quote_show_create=1"))?;
    sql(c.query_drop("SET NAMES utf8mb4"))?;
    sql(c.query_drop(MODE))?;
    // The lock, DDL, SHOW CREATE and transactions share this one session.
    // Reapply both directives on every invocation, even a completed resume.
    sql(c.query_drop(UTC))?;
    sql(c.query_drop(EXPLICIT))?;
    if !resume {
        if !databases(&mut c)?.is_empty() {
            return Err("requires empty target".into());
        }
        if receipt
            .parent()
            .unwrap_or(Path::new("."))
            .join(".")
            .canonicalize()
            .map_err(|e| e.to_string())?
            == dir.canonicalize().map_err(|e| e.to_string())?
        {
            return Err("keep receipt outside dump".into());
        }
        let mut file = fs::File::create_new(receipt).map_err(|e| e.to_string())?;
        b.initialize(&mut c, &plan)?;
        let binding = fingerprint(&mut c, &b, &plan, &uuid)?;
        let task: String =
            sql(c.query_first("SELECT HEX(RANDOM_BYTES(32))"))?.ok_or("missing task identity")?;
        sql(c.exec_drop(
            "INSERT INTO _myloader_rs_v1.chunks VALUES (0,?,?,0)",
            (&task, &binding),
        ))?;
        writeln!(file, "myloader-rs v1 {task} {binding}")
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
    }
    let binding = fingerprint(&mut c, &b, &plan, &uuid)?;
    let done = validate(&mut c, &b, &plan, receipt, &binding)?;
    sql(c.query_drop(format!("USE `{}`", b.db)))?;
    for index in done..b.chunks.len() {
        b.apply(&mut c, index)?;
    }
    println!(
        "complete: {} chunks ({done} already committed)",
        b.chunks.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restrict_data_to_native_literals() {
        assert!(insert(
            "INSERT INTO `t` (`a`,`b`,`c`) VALUES (-1.20,X'ff',NULL);",
            "t"
        ));
        for value in [
            "1); COMMIT; SELECT (1",
            "0--1",
            "X'zz'",
            "1,2",
            "DEFAULT",
            "SLEEP(1)",
            "1.",
        ] {
            assert!(!insert(
                &format!("INSERT INTO `t` (`a`) VALUES ({value});"),
                "t"
            ));
        }
        assert!(!insert("INSERT INTO `other` (`a`) VALUES (1);", "t"));
    }

    #[test]
    fn only_ignore_the_table_counter() {
        let ddl = "CREATE TABLE `a` (\n  `a` int AUTO_INCREMENT\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT=' AUTO_INCREMENT=1 '";
        assert_eq!(
            stable_ddl(&ddl.replace("InnoDB ", "InnoDB AUTO_INCREMENT=22 ")),
            ddl
        );
        assert_ne!(stable_ddl(&ddl.replace("=1 ", "=3 ")), ddl);
    }
}
