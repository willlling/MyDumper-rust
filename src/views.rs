//! A closed grammar for MySQL 8 SHOW CREATE VIEW with no default database.
//! Every identifier is quoted. There is no opaque SQL tail or expression.
use crate::foreign::ForeignKeys;
use mysql::{prelude::Queryable, Conn};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

const INVALID: &str = "unsupported or unsafe view definition";
const LIMIT: u64 = 4 * 1024 * 1024;
const CONTEXT: &str = "utf8mb4_0900_ai_ci";
fn access(target: bool) -> String {
    let privileges = if target {
        "'SHOW VIEW','CREATE VIEW','CREATE','ALTER','INSERT'"
    } else {
        "'SHOW VIEW','TRIGGER','EVENT'"
    };
    let count = if target { 5 } else { 3 };
    format!("SELECT CURRENT_USER() FROM information_schema.user_privileges
 WHERE BINARY grantee=CONCAT(CHAR(39),REPLACE(CURRENT_USER(),'@',CONCAT(CHAR(39),'@',CHAR(39))),CHAR(39))
 AND privilege_type IN ({privileges})
 HAVING COUNT(DISTINCT privilege_type)={count}")
}

pub(crate) fn bytes(dir: &Path) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    File::open(dir.join("views.json"))?
        .take(LIMIT + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(io::Error::other("view catalog exceeds 4 MiB"));
    }
    Ok(data)
}

fn quote(s: &str) -> String {
    format!("`{}`", s.replace('`', "``"))
}
fn eat(s: &mut &str, prefix: &str) -> Result<(), String> {
    *s = s.strip_prefix(prefix).ok_or(INVALID)?;
    Ok(())
}
fn id(s: &mut &str) -> Result<String, String> {
    eat(s, "`")?;
    let mut value = String::new();
    loop {
        let (part, tail) = s.split_once('`').ok_or(INVALID)?;
        value.push_str(part);
        *s = tail;
        if eat(s, "`").is_err() {
            break;
        }
        value.push('`');
    }
    if value.is_empty()
        || value.chars().count() > 64
        || value.ends_with(' ')
        || value
            .chars()
            .any(|c| c.is_control() || c > '\u{ffff}' || c == '\\')
    {
        return Err(INVALID.into());
    }
    Ok(value)
}

#[derive(Debug)]
struct View {
    ddl: String,
    name: String,
    account: String,
    parent: String,
    inputs: Vec<String>,
    outputs: Vec<String>,
}

impl View {
    fn parse(db: &str, ddl: String) -> Result<Self, String> {
        if ddl.len() > 65535 {
            return Err(INVALID.into());
        }
        let mut s = ddl.as_str();
        eat(&mut s, "CREATE ALGORITHM=UNDEFINED DEFINER=")?;
        let user = id(&mut s)?;
        eat(&mut s, "@")?;
        let host = id(&mut s)?;
        if !crate::identifier(&user)
            || !host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._%:-".contains(&c))
        {
            return Err("unsupported view definer".into());
        }
        let account = format!("{user}@{host}");
        eat(&mut s, &format!(" SQL SECURITY INVOKER VIEW `{db}`."))?;
        let name = id(&mut s)?;
        if name.contains(['.', '/']) {
            return Err(INVALID.into());
        }
        let mut outputs = Vec::new();
        if eat(&mut s, " (").is_ok() {
            loop {
                outputs.push(id(&mut s)?);
                if eat(&mut s, ",").is_err() {
                    break;
                }
            }
            eat(&mut s, ")")?;
        }
        eat(&mut s, " AS select ")?;
        let mut inputs = Vec::new();
        let mut aliases = Vec::new();
        let mut parent = None;
        loop {
            eat(&mut s, &format!("`{db}`."))?;
            let table = id(&mut s)?;
            if parent.replace(table.clone()).is_some_and(|p| p != table) {
                return Err(INVALID.into());
            }
            eat(&mut s, ".")?;
            inputs.push(id(&mut s)?);
            eat(&mut s, " AS ")?;
            aliases.push(id(&mut s)?);
            if eat(&mut s, ",").is_err() {
                break;
            }
        }
        let parent = parent.ok_or(INVALID)?;
        if s != format!(" from `{db}`.{}", quote(&parent)) {
            return Err(INVALID.into());
        }
        if outputs.is_empty() {
            outputs = aliases
        }
        if outputs.len() != inputs.len()
            || outputs
                .iter()
                .map(|v| v.to_lowercase())
                .collect::<BTreeSet<_>>()
                .len()
                != outputs.len()
        {
            return Err(INVALID.into());
        }
        Ok(Self {
            ddl,
            name,
            account,
            parent,
            inputs,
            outputs,
        })
    }
}

pub struct Views {
    db: String,
    ordered: Vec<View>,
}

impl Views {
    pub fn read(dir: &Path, keys: &ForeignKeys) -> Result<Self, String> {
        Self::read_catalog(dir, keys, false)
    }

    pub(crate) fn read_catalog(
        dir: &Path,
        keys: &ForeignKeys,
        objects: bool,
    ) -> Result<Self, String> {
        let data = bytes(dir).map_err(|e| e.to_string())?;
        let definitions: Vec<String> = serde_json::from_slice(&data).map_err(|_| INVALID)?;
        let db = &keys.db;
        if objects && definitions.is_empty() {
            return Ok(Self {
                db: db.clone(),
                ordered: vec![],
            });
        }
        let mut columns = BTreeMap::new();
        for sql in keys.schemas.values() {
            let mut table = sql.split_once("CREATE TABLE ").ok_or(INVALID)?.1;
            let name = id(&mut table)?;
            let fields = table
                .lines()
                .filter_map(|line| line.strip_prefix("  ").filter(|s| s.starts_with('`')))
                .map(|mut s| id(&mut s))
                .collect::<Result<Vec<_>, _>>()?;
            columns.insert(name, fields);
        }
        Self::order(db, columns, definitions)
    }

    fn order(
        db: &str,
        mut columns: BTreeMap<String, Vec<String>>,
        definitions: Vec<String>,
    ) -> Result<Self, String> {
        if definitions.is_empty() || definitions.len() > 1024 {
            return Err("expected 1..1024 views".into());
        }
        let mut names = columns
            .keys()
            .map(|s| s.to_lowercase())
            .collect::<BTreeSet<_>>();
        let mut pending = Vec::new();
        for sql in definitions {
            let view = View::parse(db, sql)?;
            if !names.insert(view.name.to_lowercase()) {
                return Err("duplicate view or table".into());
            }
            pending.push(view);
        }
        let mut ordered = Vec::new();
        while !pending.is_empty() {
            let i = pending
                .iter()
                .position(|v| columns.contains_key(&v.parent))
                .ok_or("missing or cyclic view dependency")?;
            let view = pending.remove(i);
            if !view
                .inputs
                .iter()
                .all(|c| columns[&view.parent].contains(c))
            {
                return Err("missing view input column".into());
            }
            columns.insert(view.name.clone(), view.outputs.clone());
            ordered.push(view);
        }
        Ok(Self {
            db: db.into(),
            ordered,
        })
    }

    pub fn capture(
        c: &mut Conn,
        db: &str,
        names: &[String],
        dir: &Path,
        objects: bool,
    ) -> Result<(), String> {
        let account: String = c
            .query_first(access(false))
            .map_err(|_| INVALID)?
            .ok_or("views require direct global SHOW VIEW, TRIGGER and EVENT")?;
        if (!objects && names.is_empty()) || names.len() > 1024 {
            return Err("expected 1..1024 views".into());
        }
        let mut definitions = Vec::new();
        let mut expected = BTreeSet::new();
        let mut size = 0;
        for name in names {
            let sql = format!("SHOW CREATE VIEW `{db}`.{}", quote(name));
            let (actual, ddl, charset, collation): (String, String, String, String) = c
                .query_first(sql)
                .map_err(|_| "cannot read view")?
                .ok_or(INVALID)?;
            size += ddl.len();
            if size > LIMIT as usize
                || actual != *name
                || charset != "utf8mb4"
                || collation != CONTEXT
            {
                return Err("unsupported view size or character context".into());
            }
            let v = View::parse(db, ddl)?;
            if v.account != account || v.name != *name {
                return Err("view requires same definer as CURRENT_USER()".into());
            }
            expected.insert((v.name, db.to_owned(), v.parent));
            definitions.push(v.ddl);
        }
        Self::verify_dependencies(c, db, expected)?;
        let mut file = File::create_new(dir.join("views.json")).map_err(|e| e.to_string())?;
        let data = serde_json::to_vec(&definitions).map_err(|_| INVALID)?;
        file.write_all(&data)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())
    }

    fn verify_dependencies(
        c: &mut Conn,
        db: &str,
        expected: BTreeSet<(String, String, String)>,
    ) -> Result<(), String> {
        // Also reject visible inbound dependencies. Only in-schema edges
        // may match the one parent per definition derived above.
        let dependencies: Vec<(String, String, String)> = c
            .exec(
                "SELECT view_name,table_schema,table_name FROM information_schema.view_table_usage
             WHERE BINARY view_schema=? OR BINARY table_schema=? LIMIT 1025",
                (db, db),
            )
            .map_err(|_| "view dependencies unavailable")?;
        if dependencies.len() != expected.len()
            || dependencies.into_iter().collect::<BTreeSet<_>>() != expected
        {
            return Err("incomplete or cross-schema view dependencies".into());
        }
        Ok(())
    }

    pub(crate) fn check_definer(&self, definer: &str) -> Result<(), String> {
        if self.ordered.iter().any(|v| v.account != definer) {
            return Err("view and trigger definers differ".into());
        }
        Ok(())
    }

    pub fn install(&self, c: &mut Conn) -> Result<(), String> {
        // SHOW CREATE omits qualifications in the current database.
        c.query_drop("USE information_schema")
            .map_err(|_| "cannot select catalog")?;
        c.query_drop(format!("SET NAMES utf8mb4 COLLATE {CONTEXT}"))
            .map_err(|_| INVALID)?;
        c.query_drop("SET SESSION sql_quote_show_create=1")
            .map_err(|_| INVALID)?;
        for v in &self.ordered {
            let qualified = format!("`{}`.{}", self.db, quote(&v.name));
            c.query_drop(&v.ddl)
                .map_err(|_| format!("CREATE VIEW failed for {qualified}"))?;
            let actual: (String, String, String, String) = c
                .query_first(format!("SHOW CREATE VIEW {qualified}"))
                .map_err(|_| "cannot verify restored view")?
                .ok_or(INVALID)?;
            if actual.0 != v.name
                || actual.1 != v.ddl
                || actual.2 != "utf8mb4"
                || actual.3 != CONTEXT
            {
                return Err(format!("restored view mismatch for {qualified}"));
            }
            c.query_drop(format!("SELECT * FROM {qualified} LIMIT 0"))
                .map_err(|_| "restored view invalid")?;
        }
        let expected = self
            .ordered
            .iter()
            .map(|v| (v.name.clone(), self.db.clone(), v.parent.clone()))
            .collect();
        Self::verify_dependencies(c, &self.db, expected)?;
        c.query_drop(format!("USE `{}`", self.db))
            .map_err(|_| "cannot select restored database")?;
        println!("{} views verified", self.ordered.len());
        Ok(())
    }

    pub fn describe(&self) {
        for v in &self.ordered {
            println!("view     {} after {}", v.name, v.parent)
        }
    }

    pub fn preflight(
        &self,
        query: impl FnOnce(&str) -> Result<String, String>,
    ) -> Result<(), String> {
        let user = query(&access(true))?;
        if user.trim_end().is_empty() || self.ordered.iter().any(|v| user.trim_end() != v.account) {
            return Err(
                "views require original definer and direct global CREATE, CREATE VIEW, SHOW VIEW, ALTER, INSERT"
                    .into(),
            );
        }
        Ok(())
    }

    pub fn restore(&self, query: impl Fn(&str) -> Result<String, String>) -> Result<(), String> {
        for v in &self.ordered {
            let name = &v.name;
            let qualified = format!("`{}`.{}", self.db, quote(name));
            let create = format!(
                "SET NAMES utf8mb4 COLLATE {CONTEXT}; \
                 SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO'; {}",
                v.ddl
            );
            query(&create).map_err(|_| "CREATE VIEW failed")?;
            let actual = query(&format!(
                "SET SESSION sql_quote_show_create=1; SHOW CREATE VIEW {qualified}"
            ))?;
            if actual.trim_end() != format!("{name}\t{}\tutf8mb4\t{CONTEXT}", v.ddl) {
                return Err("restored view definition mismatch".into());
            }
            query(&format!("SELECT * FROM {qualified} LIMIT 0"))
                .map_err(|_| "restored view invalid")?;
        }
        println!("{} views verified", self.ordered.len());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ddl(name: &str, parent: &str) -> String {
        format!("CREATE ALGORITHM=UNDEFINED DEFINER=`owner`@`%` SQL SECURITY INVOKER VIEW `db`.`{name}` AS select `db`.`{parent}`.`id` AS `id` from `db`.`{parent}`")
    }

    #[test]
    fn orders_dependencies_and_rejects_invalid_graphs() {
        let order =
            |sql| Views::order("db", BTreeMap::from([("t".into(), vec!["id".into()])]), sql);
        let views = order(vec![ddl("a", "z"), ddl("z", "t")]).unwrap();
        assert_eq!(views.ordered[0].name, "z");
        for invalid in [
            vec![],
            vec![ddl("a", "missing")],
            vec![ddl("a", "b"), ddl("b", "a")],
            vec![ddl("a", "t"), ddl("A", "t")],
            vec![ddl("t", "t")],
            vec![ddl("a", "t").replace(".`id`", ".`missing`")],
            vec![ddl("a", "t").replace(" AS select", " (`one`,`two`) AS select")],
        ] {
            assert!(order(invalid).is_err());
        }
    }

    #[test]
    fn no_unparsed_expressions_or_trailing_sql() {
        let sql = ddl("a", "t");
        for bad in [
            sql.replace("INVOKER", "DEFINER"),
            sql.replace("UNDEFINED", "MERGE"),
            sql.replace("`db`.`t`", "`outside`.`t`"),
            sql.replace("`db`.`t`.`id`", "CURRENT_USER()"),
            sql.replace("select ", "select /*!80000 1, */ "),
            sql.replace("`id`", "`line\nbreak`"),
            format!("{sql}; DROP TABLE t"),
            format!("{sql} WHERE RAND()>0"),
        ] {
            assert!(View::parse("db", bad).is_err());
        }
    }
}
