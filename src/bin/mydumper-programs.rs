//! Separate, bounded native profile. No SQL file is exposed to legacy loaders.
#[path = "mydumper-programs/grammar.rs"]
mod grammar;

use grammar::{name, table, COLLATION};
use myloader_rs::connection::Connection;
use mysql::{prelude::Queryable, Conn, Row};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{Read, Write},
    path::Path,
    process::ExitCode,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const HELP: &str =
    "mydumper-programs dump|restore DIRECTORY --database DB CONNECTION (see docs/programs.md)";
const LIMIT: u64 = 8 * 1024 * 1024;
const FILE: &str = "programs-v1.sha256";
// Sorted by stage (1F, 2P, 3E), then name. Last fields are SQL mode and SHOW CREATE.
type Object = (String, String, String, String);

#[derive(PartialEq, Debug)]
struct Archive {
    db: String,
    owner: String,
    tables: BTreeMap<String, Vec<i32>>,
    objects: Vec<Object>,
}

impl Archive {
    fn bytes(&self) -> Result<Vec<u8>> {
        let data = serde_json::to_vec(&(&self.db, &self.owner, &self.tables, &self.objects))?;
        let mut bytes =
            format!("mydumper-rs programs-v1 {:x}\n", Sha256::digest(&data)).into_bytes();
        bytes.extend(data);
        if bytes.len() as u64 > LIMIT {
            return Err("program archive exceeds 8 MiB".into());
        }
        Ok(bytes)
    }

    fn read(dir: &Path) -> Result<Self> {
        let path = dir.join(FILE);
        if fs::read_dir(dir)?.count() != 1 || !path.symlink_metadata()?.is_file() {
            return Err("expected only programs-v1.sha256".into());
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)?;
        let idx = bytes
            .iter()
            .position(|&b| b == b'\n')
            .ok_or("missing programs-v1 header")?;
        let (db, owner, tables, objects) = serde_json::from_slice(&bytes[idx + 1..])?;
        let archive = Self {
            db,
            owner,
            tables,
            objects,
        };
        if archive.bytes()? != bytes {
            return Err("programs-v1 manifest or SHA-256 mismatch".into());
        }
        Ok(archive)
    }

    fn save(&self, dir: &Path) -> Result<()> {
        self.statements()?;
        let bytes = self.bytes()?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(dir.join(FILE))?;
        Ok(())
    }

    fn restore(&self, c: &mut Conn, statements: Vec<(&str, String)>) -> Result<()> {
        let db = &self.db;
        c.query_drop(format!("CREATE DATABASE `{db}` CHARACTER SET utf8mb4 COLLATE {COLLATION} DEFAULT ENCRYPTION='N'"))?;
        c.query_drop(format!("USE `{db}`"))?;
        for (t, ids) in &self.tables {
            c.query_drop(table(t))?;
            for chunk in ids.chunks(512) {
                let values = chunk
                    .iter()
                    .map(|id| format!("({id})"))
                    .collect::<Vec<_>>()
                    .join(",");
                c.query_drop(format!("INSERT INTO `{t}` VALUES {values}"))?;
            }
        }
        for (mode, ddl) in statements {
            c.query_drop(format!("SET SESSION sql_mode='{mode}'"))?;
            c.query_drop(ddl)?;
        }
        if &capture(c, db, self.owner.clone())? != self {
            return Err("restored catalog or data differs, discard target".into());
        }
        Ok(())
    }
}

fn guard(c: &mut Conn, db: &str, restore: bool) -> Result<String> {
    let owner: String = c
        .query_first("SELECT CURRENT_USER()")?
        .ok_or("missing account")?;
    let (user, host) = owner.split_once('@').ok_or("unsupported account")?;
    if !name(user) || !matches!(host, "localhost" | "%" | "127.0.0.1") {
        return Err("unsupported account".into());
    }
    let grants: Vec<String> = c.exec(
        "SELECT privilege_type FROM information_schema.user_privileges WHERE BINARY grantee=?",
        (format!("'{user}'@'{host}'"),),
    )?;
    for privilege in ["SELECT", "EVENT", "TRIGGER", "EXECUTE", "REFERENCES"]
        .into_iter()
        .chain(
            restore
                .then_some(["CREATE", "CREATE ROUTINE", "INSERT"])
                .into_iter()
                .flatten(),
        )
    {
        if !grants.iter().any(|g| g == privilege) {
            return Err(format!("missing direct global {privilege}").into());
        }
    }
    let valid: Option<u8> = c.query_first(
        "SELECT (VERSION() LIKE '8.0.%' OR VERSION() LIKE '8.4.%')
        AND @@partial_revokes=0 AND @@global.event_scheduler IN ('OFF','DISABLED')
        AND @@global.log_bin=0 AND @@global.automatic_sp_privileges=0
        AND @@global.default_table_encryption=0
        AND CURRENT_ROLE()='NONE'",
    )?;
    if valid != Some(1) {
        return Err("unsupported MySQL version, privileges, scheduler or server settings".into());
    }
    let schemas: Vec<String> = c.query(
        "SELECT schema_name FROM information_schema.schemata
         WHERE BINARY schema_name NOT IN ('mysql','sys','information_schema','performance_schema')",
    )?;
    if (restore && !schemas.is_empty()) || (!restore && schemas != [db]) {
        return Err("expected isolated single source schema or empty target".into());
    }
    let grants: Option<u8> = c.exec_first(
        "SELECT EXISTS(SELECT 1 FROM mysql.procs_priv WHERE LOWER(Db)=?)
             OR EXISTS(SELECT 1 FROM mysql.db WHERE LOWER(Db)=? OR ? LIKE LOWER(Db))
             OR EXISTS(SELECT 1 FROM mysql.tables_priv WHERE LOWER(Db)=?)
             OR EXISTS(SELECT 1 FROM mysql.columns_priv WHERE LOWER(Db)=?)",
        (db, db, db, db, db),
    )?;
    if grants != Some(0) {
        return Err("object grants unsupported".into());
    }
    c.query_drop("SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci")?;
    c.query_drop("SET SESSION time_zone='+00:00'")?;
    c.query_drop("SET SESSION sql_quote_show_create=1")?;
    c.query_drop("SET SESSION sql_mode='STRICT_ALL_TABLES'")?;
    Ok(owner)
}

fn field(row: &Row, i: usize) -> Result<String> {
    row.get_opt(i)
        .and_then(|r| r.ok())
        .ok_or("missing SHOW CREATE metadata".into())
}

fn capture(c: &mut Conn, db: &str, owner: String) -> Result<Archive> {
    let valid: Option<u8> = c.exec_first(
        "SELECT EXISTS(SELECT 1 FROM information_schema.schemata
          WHERE BINARY schema_name=? AND default_collation_name='utf8mb4_0900_ai_ci' AND default_encryption='NO')
        AND NOT EXISTS(SELECT 1 FROM information_schema.triggers WHERE trigger_schema=?)
        AND NOT EXISTS(SELECT 1 FROM information_schema.key_column_usage WHERE referenced_table_schema=?)
        AND NOT EXISTS(SELECT 1 FROM information_schema.events WHERE event_schema=? AND
          (status<>'DISABLED' OR time_zone<>'+00:00' OR last_executed IS NOT NULL OR ends IS NOT NULL OR event_comment<>''))",
        (db, db, db, db),
    )?;
    if valid != Some(1) {
        return Err("unsupported database, trigger, foreign key or event metadata".into());
    }
    let names: Vec<(String, String, String)> = c.exec(
        "SELECT table_name,table_type,COALESCE(engine,'')
         FROM information_schema.tables WHERE table_schema=? LIMIT 65",
        (db,),
    )?;
    if names.len() > 64 {
        return Err("too many tables".into());
    }
    let mut tables = BTreeMap::new();
    for (t, kind, engine) in names {
        if !name(&t) || kind != "BASE TABLE" || engine != "InnoDB" {
            return Err("unsupported table".into());
        }
        let row: Row = c
            .query_first(format!("SHOW CREATE TABLE `{db}`.`{t}`"))?
            .ok_or("missing table")?;
        if field(&row, 1)? != table(&t) {
            return Err("expected canonical id INT PRIMARY KEY table".into());
        }
        let ids: Vec<i32> = c.query(format!(
            "SELECT id FROM `{db}`.`{t}` ORDER BY id LIMIT 10001"
        ))?;
        if ids.len() > 10000 {
            return Err("too many rows".into());
        }
        tables.insert(t, ids);
    }
    let mut objects = Vec::new();
    let items: Vec<(String, String)> = c.exec(
        "SELECT routine_type,routine_name FROM information_schema.routines WHERE routine_schema=?
         UNION ALL SELECT 'EVENT',event_name FROM information_schema.events WHERE event_schema=? LIMIT 257",
        (db, db),
    )?;
    if items.len() > 256 {
        return Err("too many programs".into());
    }
    for (kind, n) in items {
        if !name(&n) {
            return Err("unsupported program name".into());
        }
        let (tag, i) = match kind.as_str() {
            "FUNCTION" => ("1F", 2),
            "PROCEDURE" => ("2P", 2),
            "EVENT" => ("3E", 3),
            _ => return Err("unknown program".into()),
        };
        let row: Row = c
            .query_first(format!("SHOW CREATE {kind} `{db}`.`{n}`"))?
            .ok_or("missing program")?;
        if row.len() != i + 4
            || field(&row, 0)? != n
            || (i == 3 && field(&row, 2)? != "+00:00")
            || field(&row, i + 1)? != "utf8mb4"
            || field(&row, i + 2)? != COLLATION
            || field(&row, i + 3)? != COLLATION
        {
            return Err("unsupported creation context".into());
        }
        objects.push((tag.into(), n, field(&row, 1)?, field(&row, i)?));
    }
    objects.sort();
    Ok(Archive {
        db: db.into(),
        owner,
        tables,
        objects,
    })
}

fn run(args: &[String]) -> Result<()> {
    if matches!(args, [arg] if arg=="--help" || arg=="-h") {
        println!("{HELP}");
        return Ok(());
    }
    let [op, path, flag, db, rest @ ..] = args else {
        return Err(HELP.into());
    };
    if flag != "--database"
        || !name(db)
        || !myloader_rs::database(db)
        || !matches!(op.as_str(), "dump" | "restore")
    {
        return Err(HELP.into());
    }
    let (conn, extra) = Connection::parse(rest)?;
    if !extra.is_empty() {
        return Err(HELP.into());
    }
    let dir = Path::new(path);
    if op == "dump" {
        let mut c = Conn::new(conn.native("MYDUMPER")?)?;
        let owner = guard(&mut c, db, false)?;
        c.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
        c.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")?;
        let archive = capture(&mut c, db, owner)?;
        c.query_drop("COMMIT")?;
        archive.save(dir)
    } else {
        let archive = Archive::read(dir)?;
        let statements = archive.statements()?;
        if archive.db != *db {
            return Err("schema mismatch".into());
        }
        let mut c = Conn::new(conn.native("MYLOADER")?)?;
        if guard(&mut c, db, true)? != archive.owner {
            return Err("DEFINER mismatch".into());
        }
        archive.restore(&mut c, statements)
    }
}

fn main() -> ExitCode {
    match run(&env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if let Some(err) = e.downcast_ref::<mysql::Error>() {
                match err {
                    mysql::Error::MySqlError(server) => {
                        eprintln!("MySQL operation failed ({})", server.code)
                    }
                    _ => eprintln!("MySQL connection or protocol failure"),
                }
            } else {
                eprintln!("{e}")
            }
            ExitCode::FAILURE
        }
    }
}
