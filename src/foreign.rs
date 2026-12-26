//! The sealed SHOW CREATE TABLE is the single source of declarations.
//! Only canonical, single-line constraint definitions can become ALTERs.
use crate::{compression, identifier, Plan, Step};
use mysql::{prelude::Queryable, Conn};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
};

const LIMIT: u64 = 16 * 1024 * 1024;
const INVALID: &str = "unsupported native foreign key schema";

// Require positive evidence of full visibility on both sides. No role-only
// grants, ambiguous account spellings, case folding or partial revokes.
pub const VISIBLE: &str = "SELECT IF(VERSION() LIKE '8.%' AND @@lower_case_table_names=0
 AND @@partial_revokes=0 AND LENGTH(CURRENT_USER())-LENGTH(REPLACE(CURRENT_USER(),'@',''))=1
 AND COUNT(DISTINCT privilege_type)=2,1,0)
 FROM information_schema.user_privileges
 WHERE BINARY grantee=CONCAT(CHAR(39),REPLACE(CURRENT_USER(),'@',CONCAT(CHAR(39),'@',CHAR(39))),CHAR(39))
 AND privilege_type IN ('SELECT','REFERENCES')";

#[derive(Debug)]
struct Key {
    name: String,
    child: String,
    columns: Vec<String>,
    parent: String,
    referenced: Vec<String>,
    delete: String,
    update: String,
}

fn id(s: &str) -> Result<String, String> {
    s.strip_prefix('`')
        .and_then(|s| s.strip_suffix('`'))
        .filter(|s| identifier(s))
        .map(str::to_owned)
        .ok_or(INVALID.into())
}

fn columns(s: &str) -> Result<Vec<String>, String> {
    let cols = s.split(", ").map(id).collect::<Result<Vec<_>, _>>()?;
    if cols.len() > 16
        || cols
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect::<BTreeSet<_>>()
            .len()
            != cols.len()
    {
        return Err(INVALID.into());
    }
    Ok(cols)
}

fn action(s: Option<&str>) -> Result<String, String> {
    match s.unwrap_or("NO ACTION") {
        a @ ("CASCADE" | "SET NULL" | "RESTRICT" | "NO ACTION") => Ok(a.into()),
        _ => Err(INVALID.into()),
    }
}

impl Key {
    fn parse(child: &str, clause: &str) -> Result<Self, String> {
        let (name, rest) = clause.split_once(" FOREIGN KEY (").ok_or(INVALID)?;
        let (local, rest) = rest.split_once(") REFERENCES ").ok_or(INVALID)?;
        let (parent, rest) = rest.split_once(" (").ok_or(INVALID)?;
        let (remote, tail) = rest.split_once(')').ok_or(INVALID)?;
        let (tail, update) = tail
            .split_once(" ON UPDATE ")
            .map_or((tail, None), |(s, a)| (s, Some(a)));
        let delete = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(" ON DELETE ").ok_or(INVALID)?)
        };
        let columns_local = columns(local)?;
        let referenced = columns(remote)?;
        if columns_local.len() != referenced.len() {
            return Err(INVALID.into());
        }
        Ok(Self {
            name: id(name)?,
            child: child.into(),
            columns: columns_local,
            parent: id(parent)?,
            referenced,
            delete: action(delete)?,
            update: action(update)?,
        })
    }

    fn alter(&self, db: &str) -> String {
        fn list(v: &[String]) -> String {
            format!("`{}`", v.join("`, `"))
        }
        format!("ALTER TABLE `{db}`.`{}` ADD CONSTRAINT `{}` FOREIGN KEY ({}) REFERENCES `{db}`.`{}` ({}) ON DELETE {} ON UPDATE {}",
        self.child,self.name,list(&self.columns),self.parent,list(&self.referenced),self.delete,self.update)
    }
}

// SHOW CREATE uses one line per top-level entry. Reject multiline
// literals, executable comments and nested expressions spanning entries.
fn check_line(line: &str) -> Result<(), String> {
    let mut quote = None;
    let mut depth = 0;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                if chars.peek() == Some(&q) {
                    chars.next();
                } else {
                    quote = None;
                }
            } else if c == '\\' && q != '`' {
                chars.next();
            }
            continue;
        }
        match c {
            '`' | '\'' | '"' => quote = Some(c),
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ')' | ';' | '#' | '/' | '\r' => return Err(INVALID.into()),
            '-' if chars.peek() == Some(&'-') => return Err(INVALID.into()),
            ',' if depth == 0 => return Err(INVALID.into()),
            _ => (),
        }
    }
    if quote.is_some() || depth != 0 {
        return Err(INVALID.into());
    }
    Ok(())
}

fn split(table: &str, sql: &str) -> Result<(String, Vec<Key>), String> {
    let (prefix, body) = sql
        .split_once(&format!("CREATE TABLE `{table}` (\n"))
        .ok_or(INVALID)?;
    let mode = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';\n";
    if !matches!(prefix.strip_prefix(mode),Some(""|"SET SESSION time_zone='+00:00';\nSET SESSION explicit_defaults_for_timestamp=1;\n")){
        return Err(INVALID.into());
    }
    let (body, options) = body.split_once("\n) ENGINE=InnoDB").ok_or(INVALID)?;
    let suffix = options.strip_suffix(";\n").ok_or(INVALID)?;
    if suffix.contains('\n') {
        return Err(INVALID.into());
    }
    check_line(suffix)?;
    let mut kept = Vec::new();
    let mut keys = Vec::new();
    for line in body.split(",\n") {
        if line.contains('\n') {
            return Err(INVALID.into());
        }
        check_line(line)?;
        let entry = line.strip_prefix("  ").ok_or(INVALID)?;
        if let Some(clause) = entry.strip_prefix("CONSTRAINT ") {
            keys.push(Key::parse(table, clause)?);
        } else if entry.starts_with('`')
            || ["PRIMARY KEY ", "UNIQUE KEY ", "KEY "]
                .iter()
                .any(|p| entry.starts_with(p))
        {
            kept.push(line);
        } else {
            return Err(INVALID.into());
        }
    }
    if kept.is_empty() {
        return Err(INVALID.into());
    }
    Ok((
        format!(
            "{prefix}CREATE TABLE `{table}` (\n{}\n) ENGINE=InnoDB{options}",
            kept.join(",\n")
        ),
        keys,
    ))
}

pub struct ForeignKeys {
    pub(crate) db: String,
    pub schemas: BTreeMap<String, String>,
    keys: BTreeMap<String, Key>,
}

impl ForeignKeys {
    pub fn read(dir: &Path, plan: &Plan) -> Result<Self, String> {
        let mut db = None;
        let mut keys = BTreeMap::new();
        let mut schemas = BTreeMap::new();
        let mut names = BTreeSet::new();
        let mut remaining = LIMIT;
        for (step, file) in &plan.files {
            match step {
                Step::Database(name) => {
                    if db.replace(name.clone()).is_some() {
                        return Err(INVALID.into());
                    }
                }
                Step::Table(_, table) => {
                    let mut sql = String::new();
                    compression::input(&dir.join(file))
                        .and_then(|r| r.take(remaining + 1).read_to_string(&mut sql))
                        .map_err(|e| e.to_string())?;
                    remaining = remaining
                        .checked_sub(sql.len() as u64)
                        .ok_or("foreign key schemas exceed 16 MiB")?;
                    let (base, parsed) = split(table, &sql)?;
                    schemas.insert(file.clone(), base);
                    for key in parsed {
                        if !names.insert(key.name.to_ascii_lowercase()) {
                            return Err(INVALID.into());
                        }
                        keys.insert(key.name.clone(), key);
                    }
                }
                Step::Data(..) => (),
            }
        }
        let db = db.ok_or(INVALID)?;
        if keys.is_empty() && !plan.views {
            return Err("no foreign key declarations".into());
        }
        for k in keys.values() {
            if !plan
                .files
                .contains_key(&Step::Table(db.clone(), k.parent.clone()))
            {
                return Err("missing referenced table".into());
            }
        }
        Ok(Self { db, schemas, keys })
    }

    pub fn alters(&self) -> impl Iterator<Item = String> + '_ {
        self.keys
            .values()
            .map(|k| format!("SET SESSION foreign_key_checks=1; {}", k.alter(&self.db)))
    }

    pub(crate) fn validate_tables(
        &self,
        tables: &BTreeMap<String, crate::triggers::Table>,
    ) -> Result<(), String> {
        for k in self.keys.values() {
            let child = tables.get(&k.child).ok_or("missing child table")?;
            let parent = tables.get(&k.parent).ok_or("missing parent table")?;
            if !parent.unique.contains(&k.referenced)
                || !child.indexes.iter().any(|idx| idx.starts_with(&k.columns))
            {
                return Err(format!(
                    "missing supporting or unique parent index for {}",
                    k.name
                ));
            }
            for (local, remote) in k.columns.iter().zip(&k.referenced) {
                let (ty, nullable) = child
                    .columns
                    .get(local)
                    .ok_or("missing foreign key column")?;
                let (other, _) = parent
                    .columns
                    .get(remote)
                    .ok_or("missing referenced column")?;
                if ty != other || (!nullable && (k.delete == "SET NULL" || k.update == "SET NULL"))
                {
                    return Err(format!("incompatible column for foreign key {}", k.name));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn verify_catalog(&self, c: &mut Conn) -> Result<(), String> {
        let rows: Vec<Option<String>> = c
            .query(self.query())
            .map_err(|_| "cannot read foreign key catalog")?;
        self.verify(rows.iter().map(|row| row.as_deref().unwrap_or_default()))
    }

    pub fn install(&self, c: &mut Conn) -> Result<(), String> {
        c.query_drop("SET SESSION foreign_key_checks=1")
            .map_err(|_| "cannot enable foreign key checks")?;
        for key in self.keys.values() {
            c.query_drop(key.alter(&self.db)).map_err(|_| {
                format!(
                    "foreign key ALTER failed for {} on {} (check for orphan rows and privileges)",
                    key.name, key.child
                )
            })?;
        }
        self.verify_catalog(c)?;
        println!("{} foreign keys verified", self.keys.len());
        Ok(())
    }

    pub fn query(&self) -> String {
        let db = &self.db;
        format!("SELECT CONCAT(k.table_schema,':',k.table_name,':',k.constraint_name,':',k.ordinal_position,':',
         k.column_name,':',k.referenced_table_schema,':',k.referenced_table_name,':',k.referenced_column_name,':',
         r.delete_rule,':',r.update_rule)
         FROM information_schema.key_column_usage k
         LEFT JOIN information_schema.referential_constraints r
         ON r.constraint_schema=k.constraint_schema AND r.constraint_name=k.constraint_name AND r.table_name=k.table_name
         WHERE k.referenced_table_name IS NOT NULL AND (BINARY k.table_schema='{db}' OR BINARY k.referenced_table_schema='{db}')
         ORDER BY BINARY k.constraint_name,k.ordinal_position")
    }

    pub fn verify<'a>(&self, actual: impl Iterator<Item = &'a str>) -> Result<(), String> {
        let db = &self.db;
        let expected = self.keys.values().flat_map(|k| {
            k.columns
                .iter()
                .zip(&k.referenced)
                .enumerate()
                .map(move |(i, (col, remote))| {
                    format!(
                        "{db}:{}:{}:{}:{col}:{db}:{}:{remote}:{}:{}",
                        k.child,
                        k.name,
                        i + 1,
                        k.parent,
                        k.delete,
                        k.update
                    )
                })
        });
        if !expected.eq(actual) {
            return Err("foreign key catalog mismatch or incomplete visibility".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const FK: &str = "`rel` FOREIGN KEY (`y`, `x`) REFERENCES `z` (`b`, `a`) ON DELETE SET NULL ON UPDATE CASCADE";

    #[test]
    fn preserve_literals_and_indexes() {
        let base="SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';\nCREATE TABLE `a` (\n  `x` int COMMENT 'CONSTRAINT fk FOREIGN KEY (x), foo',\n  `y` int,\n  KEY `k` (`y`,`x`)";
        let suffix = "\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;\n";
        let sql = format!("{base},\n  CONSTRAINT {FK}{suffix}");
        let (ddl, keys) = split("a", &sql).unwrap();
        assert_eq!(ddl, format!("{base}{suffix}"));
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].alter("shop"),"ALTER TABLE `shop`.`a` ADD CONSTRAINT `rel` FOREIGN KEY (`y`, `x`) REFERENCES `shop`.`z` (`b`, `a`) ON DELETE SET NULL ON UPDATE CASCADE");
        for bad in [
            sql.replace("foo'", "foo"),
            sql.replace("foo", "foo,\n  CONSTRAINT injected"),
            sql.replace("ENGINE=InnoDB", "ENGINE=InnoDB; DROP TABLE t"),
            sql.replace("SET NULL", "SET DEFAULT"),
        ] {
            assert!(split("a", &bad).is_err());
        }
    }

    #[test]
    fn reject_extra_sql_and_unsupported_names() {
        for bad in [
            format!("{FK}; DROP TABLE t"),
            FK.replace("`z`", "`db`.`z`"),
            FK.replace("`a`", "`B`"),
            FK.replace("`b`, ", ""),
            FK.replace("rel", "re-l"),
            FK.replace("rel", "r``el"),
        ] {
            assert!(Key::parse("a", &bad).is_err());
        }
    }

    #[test]
    fn compare_all_rows_in_order() {
        let keys = ForeignKeys {
            db: "shop".into(),
            schemas: BTreeMap::new(),
            keys: BTreeMap::from([("rel".into(), Key::parse("a", FK).unwrap())]),
        };
        let first = "shop:a:rel:1:y:shop:z:b:SET NULL:CASCADE";
        let second = "shop:a:rel:2:x:shop:z:a:SET NULL:CASCADE";
        keys.verify([first, second].into_iter()).unwrap();
        assert!(keys.verify([second, first].into_iter()).is_err());
        assert!(keys.verify([first].into_iter()).is_err());
        assert!(keys.verify([first, second, second].into_iter()).is_err());
        for field in first.split(':') {
            assert!(keys
                .verify([first.replace(field, "other").as_str(), second].into_iter())
                .is_err());
        }
    }
}
