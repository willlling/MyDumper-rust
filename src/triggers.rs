//! Staged archives always carry explicit SQL suffixes. Ordinary readers
//! cannot mistake one for a table-only dump if the catalogs disappear.
use super::{database, identifier, parse, Plan, Step, MAX_FILES};
use crate::{compression, foreign::ForeignKeys, sql_name, views::Views};
use mysql::{prelude::Queryable, Conn};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    sync::LazyLock,
};

type Result<T> = std::result::Result<T, String>;
const INDEX: &str = "triggers.manifest";
const DATA: &str = "triggers.json";
const LIMIT: u64 = 8 << 20;
const MAX: usize = 4096;
const COLLATION: &str = "utf8mb4_0900_ai_ci";
const MODE: &str = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';\n";

fn sql<T>(r: mysql::Result<T>) -> Result<T> {
    r.map_err(|_| "trigger operation failed; check catalog visibility and privileges".into())
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Trigger {
    table: String,
    event: String,
    order: u64,
    name: String,
    body: String,
    definer: String,
    mode: String,
    client: String,
    connection: String,
    database: String,
}

#[derive(Serialize, Deserialize, PartialEq)]
pub struct Triggers {
    schema: String,
    entries: Vec<Trigger>,
}

fn account(value: &str) -> Result<(&str, &str)> {
    value
        .split_once('@')
        .filter(|(user, host)| {
            identifier(user)
                && user.len() <= 32
                && (identifier(host) || matches!(*host, "%" | "127.0.0.1"))
        })
        .ok_or_else(|| "unsupported trigger account".into())
}

// Positive evidence even for an empty catalog. Compare quoted grantees
// bytewise, never by the server's case/accent insensitive collation.
fn access(c: &mut Conn, target: bool) -> Result<String> {
    let (version, who, unsupported, needs_super): (String, String, u8, u8) = sql(c.query_first(
        "SELECT VERSION(), CURRENT_USER(), @@partial_revokes OR @@lower_case_table_names=1,
             @@log_bin AND NOT @@log_bin_trust_function_creators",
    ))?
    .ok_or("missing server settings")?;
    let (user, host) = account(&who)?;
    if unsupported != 0 || !(version.starts_with("8.0.") || version.starts_with("8.4.")) {
        return Err(
            "triggers require MySQL 8.0/8.4 with case-preserving names and no partial revokes"
                .into(),
        );
    }
    let grants: Vec<String> = sql(c.exec(
        "SELECT privilege_type FROM information_schema.user_privileges WHERE BINARY grantee=?",
        (format!("'{user}'@'{host}'"),),
    ))?;
    let mut required = vec!["SELECT", "TRIGGER", "UPDATE"];
    if target {
        required.extend(["CREATE", "INSERT"]);
        if needs_super != 0 {
            required.push("SUPER");
        }
    } else {
        required.push("EVENT");
    }
    for name in required {
        if !grants.iter().any(|g| g == name) {
            return Err(format!("triggers require direct global {name}"));
        }
    }
    Ok(who)
}

pub fn capture(c: &mut Conn, db: &str, objects: bool) -> Result<Triggers> {
    let who = access(c, false)?;
    read_catalog(c, db, &who, objects)
}

fn read_catalog(c: &mut Conn, db: &str, who: &str, objects: bool) -> Result<Triggers> {
    let rows = sql(c.exec_iter(
        "SELECT event_object_table,event_manipulation,action_order,trigger_name,action_statement,
         definer,sql_mode,character_set_client,collation_connection,database_collation,
         action_timing, event_object_schema
         FROM information_schema.triggers WHERE BINARY trigger_schema=?
         ORDER BY BINARY event_object_table,BINARY event_manipulation,action_order LIMIT 4097",
        (db,),
    ))?;
    let mut entries = Vec::new();
    for row in rows {
        let (
            table,
            event,
            order,
            name,
            body,
            definer,
            mode,
            client,
            connection,
            database,
            timing,
            schema,
        ): (
            String,
            String,
            u64,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
        ) = mysql::from_row_opt(sql(row)?).map_err(|_| "incomplete trigger metadata")?;
        if timing != "BEFORE" || schema != db || definer != who || body.len() > 512 {
            return Err("requires same-schema BEFORE trigger with CURRENT_USER as original DEFINER and short body".into());
        }
        entries.push(Trigger {
            table,
            event,
            order,
            name,
            body,
            definer,
            mode,
            client,
            connection,
            database,
        });
    }
    let set = Triggers {
        schema: db.into(),
        entries,
    };
    set.validate(objects)?;
    Ok(set)
}

fn assignment(body: &str, update: bool) -> Result<Vec<String>> {
    // No SQL lexer fallback. Even whitespace is limited to ASCII spaces.
    static GRAMMAR: LazyLock<Regex> = LazyLock::new(|| {
        let col = r"(?:[a-z_][a-z0-9_]{0,63}|`[a-z_][a-z0-9_]{0,63}`)";
        let term = format!(r"(?:(?:new|old)\.{col}|[0-9]{{1,9}})");
        Regex::new(&format!(
            r"(?i-u)\Aset +new\.{col} *= *{term}(?: *[+*-] *{term})?\z"
        ))
        .unwrap()
    });
    if body.len() > 512 || !GRAMMAR.is_match(body) {
        return Err("unsupported trigger assignment".into());
    }
    let mut deps = Vec::new();
    for token in body.split([' ', '=', '+', '-', '*']) {
        if let Some((row, col)) = token.split_once('.') {
            if row.eq_ignore_ascii_case("old") && !update {
                return Err("OLD requires UPDATE".into());
            }
            deps.push(col.trim_matches('`').to_owned());
        }
    }
    Ok(deps)
}

impl Triggers {
    fn validate(&self, objects: bool) -> Result<()> {
        if !database(&self.schema)
            || self.schema.eq_ignore_ascii_case("_myloader_rs_v1")
            || (!objects && self.entries.is_empty())
            || self.entries.len() > MAX
        {
            return Err("requires 1..4096 triggers in one supported database".into());
        }
        let mut names = BTreeSet::new();
        let mut previous: Option<&Trigger> = None;
        for t in &self.entries {
            account(&t.definer)?;
            if !identifier(&t.name)
                || !identifier(&t.table)
                || !names.insert(t.name.to_ascii_lowercase())
                || !matches!(t.event.as_str(), "INSERT" | "UPDATE")
                || t.client != "utf8mb4"
                || !matches!(
                    t.connection.as_str(),
                    COLLATION | "utf8mb4_bin" | "utf8mb4_unicode_ci"
                )
                || t.database != COLLATION
                || t.mode.len() > 512
                || !t.mode.bytes().all(|b| {
                    b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'_' | b',')
                })
            {
                return Err("invalid trigger name, event, charset, collation or SQL mode".into());
            }
            if previous.is_some_and(|p| {
                (&p.table, &p.event, p.order) >= (&t.table, &t.event, t.order)
                    || p.definer != t.definer
            }) || t.order
                != previous
                    .filter(|p| p.table == t.table && p.event == t.event)
                    .map_or(1, |p| p.order + 1)
            {
                return Err("inconsistent trigger order or definer".into());
            }
            assignment(&t.body, t.event == "UPDATE")?;
            previous = Some(t);
        }
        Ok(())
    }

    pub fn preflight(&self, c: &mut Conn) -> Result<()> {
        let user = access(c, true)?;
        if self.entries.first().is_some_and(|t| t.definer != user) {
            return Err("restore requires exact original trigger DEFINER".into());
        }
        for t in &self.entries {
            t.settings(c)?;
        }
        Ok(())
    }

    pub fn install(&self, c: &mut Conn) -> Result<()> {
        for t in &self.entries {
            t.settings(c)?;
            let (user, host) = account(&t.definer)?;
            sql(c.query_drop(format!(
                "CREATE DEFINER=`{user}`@`{host}` TRIGGER `{}` BEFORE {} ON `{}` FOR EACH ROW {}",
                t.name, t.event, t.table, t.body
            )))?;
            if c.warnings() != 0 {
                return Err("unexpected CREATE TRIGGER warning".into());
            }
        }
        if read_catalog(
            c,
            &self.schema,
            self.entries.first().map_or("", |t| &t.definer),
            true,
        )? != *self
        {
            return Err("restored trigger catalog differs".into());
        }
        println!("verified {} triggers", self.entries.len());
        Ok(())
    }
}

impl Trigger {
    fn settings(&self, c: &mut Conn) -> Result<()> {
        sql(c.query_drop(format!("SET NAMES utf8mb4 COLLATE {}", self.connection)))?;
        sql(c.exec_drop("SET SESSION sql_mode=?", (&self.mode,)))?;
        let actual: Option<(String, String, String)> =
            sql(c.query_first("SELECT @@sql_mode,@@character_set_client,@@collation_connection"))?;
        if actual
            != Some((
                self.mode.clone(),
                self.client.clone(),
                self.connection.clone(),
            ))
        {
            return Err("cannot preserve trigger session settings".into());
        }
        Ok(())
    }
}

fn read(path: &Path) -> Result<Vec<u8>> {
    let mut data = vec![];
    File::open(path)
        .and_then(|f| f.take(LIMIT + 1).read_to_end(&mut data))
        .map_err(|e| e.to_string())?;
    if data.is_empty() || data.len() as u64 > LIMIT {
        return Err("invalid trigger metadata or DDL size".into());
    }
    Ok(data)
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = File::create_new(path).map_err(|e| e.to_string())?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())
}

// Accept only SHOW CREATE forms whose dependencies we can prove offline.
#[derive(Default)]
pub(crate) struct Table {
    pub columns: BTreeMap<String, (String, bool)>,
    pub unique: Vec<Vec<String>>,
    pub indexes: Vec<Vec<String>>,
}

fn columns(table: &str, ddl: &str, objects: bool) -> Result<Table> {
    static COLUMN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"\A  `([a-zA-Z_][a-zA-Z0-9_]{0,63})` ((?:tinyint|smallint|mediumint|int|bigint)(?: unsigned)?)( NOT NULL)?(?: DEFAULT (?:NULL|'-?[0-9]+'))?(?: AUTO_INCREMENT)?\z"
    ).unwrap()
    });
    static OPTIONS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"\AENGINE=InnoDB (?:AUTO_INCREMENT=[0-9]+ )?DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;\n\z"
    ).unwrap()
    });
    let (body, _) = ddl
        .strip_prefix(&format!("{MODE}CREATE TABLE `{table}` (\n"))
        .and_then(|s| s.split_once("\n) "))
        .filter(|(_, tail)| OPTIONS.is_match(tail))
        .ok_or("unsupported trigger table DDL or collation")?;
    let mut result = Table::default();
    let mut indexes = BTreeSet::new();
    let mut folded = BTreeSet::new();
    for line in body.split(",\n") {
        if let Some(fields) = COLUMN.captures(line) {
            if !indexes.is_empty() || !folded.insert(fields[1].to_ascii_lowercase()) {
                return Err("duplicate or misplaced trigger table column".into());
            }
            result.columns.insert(
                fields[1].to_owned(),
                (fields[2].to_owned(), fields.get(3).is_none()),
            );
            continue;
        }
        let (name, unique, list) = if let Some(list) = line.strip_prefix("  PRIMARY KEY (") {
            ("PRIMARY", true, list)
        } else {
            let unique = line.starts_with("  UNIQUE KEY ");
            let (name, list) = line
                .strip_prefix("  UNIQUE KEY `")
                .or_else(|| line.strip_prefix("  KEY `"))
                .and_then(|s| s.split_once("` ("))
                .filter(|(n, _)| objects && identifier(n))
                .ok_or("unsupported trigger column or index")?;
            (name, unique, list)
        };
        let mut cols = vec![];
        for part in list.strip_suffix(')').ok_or("invalid index")?.split(',') {
            let col = part
                .strip_prefix('`')
                .and_then(|s| s.strip_suffix('`'))
                .filter(|s| result.columns.contains_key(*s))
                .ok_or("unknown index column")?;
            if cols.iter().any(|c| c == col) {
                return Err("repeated index column".into());
            }
            cols.push(col.to_owned());
        }
        if (!objects && cols.len() != 1)
            || cols.len() > 16
            || !indexes.insert(name.to_ascii_lowercase())
        {
            return Err("invalid trigger table index".into());
        }
        if unique {
            result.unique.push(cols.clone());
        }
        result.indexes.push(cols);
    }
    Ok(result)
}

const OBJECT_INDEX: &str = "objects.manifest";

pub struct Archive {
    pub plan: Plan,
    pub triggers: Triggers,
    pub staged: Option<(ForeignKeys, Views)>,
}

impl Triggers {
    pub fn verify_objects(&self, dir: &Path, c: &mut Conn, written: usize) -> Result<()> {
        let archive = self.prepare(dir, written, true)?;
        let (keys, _) = archive.staged.unwrap();
        keys.verify_catalog(c)?;
        write(
            &dir.join(OBJECT_INDEX),
            archive.plan.verified_manifest().unwrap(),
        )
    }

    fn prepare(&self, dir: &Path, written: usize, objects: bool) -> Result<Archive> {
        let data = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        write(&dir.join(DATA), &data)?;
        let archive = inventory(dir, true, objects)?;
        if archive.triggers != *self || archive.plan.files.len() != written {
            return Err("unexpected trigger output inventory".into());
        }
        Ok(archive)
    }

    pub fn seal(&self, dir: &Path, written: usize) -> Result<()> {
        let archive = self.prepare(dir, written, false)?;
        write(&dir.join(INDEX), archive.plan.verified_manifest().unwrap())?;
        fs::remove_file(dir.join("dump.partial")).map_err(|e| e.to_string())
    }
}

pub fn scan(dir: &Path, objects: bool) -> Result<Archive> {
    inventory(dir, false, objects)
}

fn inventory(dir: &Path, sealing: bool, objects: bool) -> Result<Archive> {
    let index_name = if objects { OBJECT_INDEX } else { INDEX };
    let suffix = if objects {
        ".objects.native.sql"
    } else {
        ".trg.native.sql"
    };
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.file_type().map_err(|e| e.to_string())?.is_file() {
            return Err("expected regular staged backup files".into());
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "invalid filename")?;
        if name == DATA
            || (objects && name == "views.json")
            || name == if sealing { "dump.partial" } else { index_name }
        {
            continue;
        }
        let sql = if objects { sql_name(&name) } else { &name };
        let step = sql
            .strip_suffix(suffix)
            .and_then(|stem| parse(&format!("{stem}.native.sql")))
            .ok_or("unexpected file in staged backup")?;
        if files.len() >= MAX_FILES || files.insert(step, name).is_some() {
            return Err("duplicate or excessive SQL files".into());
        }
    }
    let data = read(&dir.join(DATA))?;
    let triggers: Triggers =
        serde_json::from_slice(&data).map_err(|_| "invalid trigger metadata")?;
    if serde_json::to_vec(&triggers).map_err(|e| e.to_string())? != data {
        return Err("noncanonical trigger metadata".into());
    }
    triggers.validate(objects)?;
    let mut plan = Plan {
        files,
        native: true,
        views: objects,
        ..Plan::default()
    };
    let keys = objects.then(|| ForeignKeys::read(dir, &plan)).transpose()?;
    let db = &triggers.schema;
    let mut tables = BTreeMap::new();
    let mut folded = BTreeSet::new();
    let mut database_seen = false;
    let mut next = BTreeMap::new();
    for (step, name) in &plan.files {
        match step {
            Step::Database(d) if d == db => {
                let expected=format!("{MODE}CREATE DATABASE `{db}` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE {COLLATION} */ /*!80016 DEFAULT ENCRYPTION='N' */;\n");
                let mut ddl = Vec::new();
                compression::input(&dir.join(name))
                    .and_then(|r| r.take(LIMIT + 1).read_to_end(&mut ddl))
                    .map_err(|e| e.to_string())?;
                if ddl != expected.as_bytes() {
                    return Err("unsupported trigger database defaults".into());
                }
                database_seen = true;
            }
            Step::Table(d, t) if d == db && folded.insert(t.to_ascii_lowercase()) => {
                let original;
                let ddl = if let Some(keys) = &keys {
                    &keys.schemas[name]
                } else {
                    original = String::from_utf8(read(&dir.join(name))?)
                        .map_err(|_| "invalid trigger DDL")?;
                    &original
                };
                tables.insert(t.clone(), columns(t, ddl, objects)?);
            }
            Step::Data(d, t, n) if d == db && tables.contains_key(t) => {
                let index = next.entry(t).or_insert(0);
                if n != index || sql_name(name) != format!("{db}.{t}.{n:05}{suffix}") {
                    return Err("invalid trigger data sequence".into());
                }
                *index += 1;
            }
            _ => return Err("unexpected database or missing trigger table".into()),
        }
    }
    if !database_seen {
        return Err("missing trigger database".into());
    }
    for t in &triggers.entries {
        let cols = tables.get(&t.table).ok_or("missing trigger table")?;
        for col in assignment(&t.body, t.event == "UPDATE")? {
            if !cols.columns.contains_key(&col) {
                return Err("missing trigger column".into());
            }
        }
    }
    let staged = if let Some(keys) = keys {
        keys.validate_tables(&tables)?;
        let views = Views::read_catalog(dir, &keys, true)?;
        if let Some(t) = triggers.entries.first() {
            views.check_definer(&t.definer)?;
        }
        Some((keys, views))
    } else {
        None
    };
    let version = if objects { "objects-v1" } else { "triggers-v1" };
    let mut manifest = format!(
        "mydumper-rs {version} sha256\n{:x} {} {DATA}\n",
        Sha256::digest(&data),
        data.len()
    )
    .into_bytes();
    if objects {
        let data = crate::views::bytes(dir).map_err(|e| e.to_string())?;
        writeln!(
            manifest,
            "{:x} {} views.json",
            Sha256::digest(&data),
            data.len()
        )
        .unwrap();
    }
    for name in plan.files.values() {
        let mut digest = Sha256::new();
        let size = File::open(dir.join(name))
            .and_then(|mut f| std::io::copy(&mut f, &mut digest))
            .map_err(|e| e.to_string())?;
        if size == 0 {
            return Err("empty trigger SQL file".into());
        }
        writeln!(manifest, "{:x} {size} {name}", digest.finalize()).unwrap();
    }
    writeln!(
        manifest,
        "complete {}",
        plan.files.len() + 1 + usize::from(objects)
    )
    .unwrap();
    if manifest.len() as u64 > LIMIT {
        return Err("staged manifest exceeds 8 MiB".into());
    }
    if !sealing && read(&dir.join(index_name))? != manifest {
        return Err("staged manifest or SHA-256 mismatch".into());
    }
    plan.verified = Some(manifest);
    Ok(Archive {
        plan,
        triggers,
        staged,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_assignment_grammar() {
        assert_eq!(
            assignment("set NEW.`total`=OLD.total + new.qty", true).unwrap(),
            ["total", "total", "qty"]
        );
        assert_eq!(assignment("SET NEW.qty = 3", false).unwrap(), ["qty"]);
        for body in [
            "SET NEW.n=OLD.n",
            "SET NEW.n=(SELECT n FROM other.t)",
            "SET NEW.n=other.fn(NEW.n)",
            "SET NEW.n=1; CALL x()",
            "SET NEW.n=1 /*!80000 + 1 */",
            "SET NEW.n=1 -- tail",
            "SET NEW.n=1\n",
            "SET NEW.n=@@session.sql_mode",
            "BEGIN SET NEW.n=1; END",
            "SET NEW.n=1, NEW.b=2",
            "PREPARE s FROM @sql",
            "EXECUTE s",
            "CALL p()",
            "SET NEW.n=NEW.n--1",
            "SET NEW.n=NEW.`a``b`",
            "SET NEW.n=NEW.x + 1 + 2",
        ] {
            assert!(assignment(body, false).is_err(), "{body}");
        }
    }

    #[test]
    fn reject_hidden_ddl_dependencies() {
        let ddl=format!("{MODE}CREATE TABLE `t` (\n  `n` int DEFAULT NULL\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE={COLLATION};\n");
        assert!(columns("t", &ddl, false).unwrap().columns.contains_key("n"));
        for spec in [
            "DEFAULT (RAND())",
            "AS (1) STORED",
            "DEFAULT NULL,\n  FOREIGN KEY (`n`) REFERENCES `x` (`n`)",
            "DEFAULT NULL /*!12345 INVISIBLE */",
        ] {
            assert!(columns("t", &ddl.replace("DEFAULT NULL", spec), false).is_err());
        }
    }
}
