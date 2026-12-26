//! One connection, transaction, file budget and native inventory for all databases.
use super::{
    database, identifier, source, Conn, Dump, OptsBuilder, Plan, Queryable, Result, Snapshot,
    MAX_FILES, SNAPSHOT,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;

pub(super) const HELP: &str = "mydumper-rs DIRECTORY --databases DB[,DB...] [--include-tables DB.TABLE[,DB.TABLE...] | --exclude-tables DB.TABLE[,DB.TABLE...]] CONNECTION --rows-per-file N [--compress gzip|zstd] --backup-lock
Exact names only. Freeze DDL and grants. See docs/selection.md.";

// Reject server-local placement options before they can reach a restore.
// Be conservative even when a comment or string contains a marker.
pub(super) fn check_storage(ddl: &str) -> Result<()> {
    let upper = ddl.to_ascii_uppercase();
    if [
        "DATA DIRECTORY",
        "INDEX DIRECTORY",
        "TABLESPACE ",
        "ENGINE_ATTRIBUTE",
    ]
    .iter()
    .any(|marker| upper.contains(marker))
    {
        return Err("unsupported table storage options".into());
    }
    Ok(())
}

pub(super) struct Selection<'a> {
    databases: BTreeMap<&'a str, BTreeSet<&'a str>>,
    include: bool,
}

impl<'a> Selection<'a> {
    pub(super) fn parse(list: &'a str, args: &'a [String]) -> Result<(Self, &'a [String])> {
        let mut databases = BTreeMap::new();
        let mut folded = BTreeSet::new();
        for db in list.split(',') {
            if !database(db) || !folded.insert(db.to_ascii_lowercase()) {
                return Err("invalid, reserved or duplicate database".into());
            }
            databases.insert(db, BTreeSet::new());
        }
        let mut include = false;
        let mut rest = args;
        if let [flag, tables, tail @ ..] = args {
            if matches!(flag.as_str(), "--include-tables" | "--exclude-tables") {
                include = flag == "--include-tables";
                rest = tail;
                for pair in tables.split(',') {
                    let (db, table) = pair.split_once('.').ok_or(HELP)?;
                    let names = databases
                        .get_mut(db)
                        .ok_or("filter outside selected databases")?;
                    if !identifier(table) || !names.insert(table) {
                        return Err("invalid or duplicate table filter".into());
                    }
                }
                if include && databases.values().any(BTreeSet::is_empty) {
                    return Err("include at least one table from every database".into());
                }
            }
        }
        Ok((Self { databases, include }, rest))
    }

    pub(super) fn first(&self) -> &'a str {
        self.databases
            .first_key_value()
            .expect("nonempty validated database list")
            .0
    }

    fn resolve(&self, db: &str, mut tables: Vec<String>) -> Result<Vec<String>> {
        let requested = &self.databases[db];
        let mut seen = BTreeSet::new();
        let mut matched = 0;
        for name in &tables {
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err(format!("case collision in {db}").into());
            }
            matched += usize::from(requested.contains(name.as_str()));
        }
        if matched != requested.len() {
            return Err(format!("unknown table filter in {db}").into());
        }
        tables.retain(|name| requested.contains(name.as_str()) == self.include);
        if tables.is_empty() {
            return Err(format!("empty selection in {db}").into());
        }
        Ok(tables)
    }

    pub(super) fn export(self, mut dump: Dump<'a>, opts: OptsBuilder) -> Result<()> {
        // Cross-schema incoming references require visibility outside the list.
        // Check global grants before taking the single backup lock.
        let mut c = source(Conn::new(opts))?;
        Snapshot::Default.prepare(&mut c, dump.db)?;
        let visible: Option<u8> = source(c.query_first(
            "SELECT EXISTS(SELECT 1 FROM information_schema.user_privileges
             WHERE privilege_type='REFERENCES'
             AND BINARY grantee=CONCAT(CHAR(39), REPLACE(CURRENT_USER(),'@',
                 CONCAT(CHAR(39),'@',CHAR(39))),CHAR(39)))",
        ))?;
        if visible != Some(1) {
            return Err("requires direct global REFERENCES".into());
        }
        dump.snapshot.prepare(&mut c, dump.db)?;
        Dump::prepare(&mut c)?;
        source(c.query_drop(SNAPSHOT))?;

        let mut selected = Vec::new();
        let mut minimum_files = self.databases.len();
        for &db in self.databases.keys() {
            dump.db = db;
            let incoming: Option<u8> = source(c.exec_first(
                "SELECT EXISTS(SELECT 1 FROM information_schema.key_column_usage
                 WHERE LOWER(referenced_table_schema)=?)",
                (db.to_ascii_lowercase(),),
            ))?;
            if incoming != Some(0) {
                return Err(format!("incoming foreign key in {db}").into());
            }
            let tables = self.resolve(db, dump.catalog(&mut c)?)?;
            minimum_files += tables.len();
            if minimum_files > MAX_FILES {
                return Err("too many selected tables".into());
            }
            selected.push((db, tables));
        }
        for (db, tables) in selected {
            dump.db = db;
            for name in tables {
                let rows = dump.table(&mut c, &name)?;
                println!("{db}.{name}: {rows} rows");
            }
        }
        source(c.query_drop("COMMIT"))?;
        dump.snapshot.release(&mut c)?;
        drop(c);
        Plan::seal(dump.dir, dump.written.load(Ordering::Relaxed))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuse_external_storage() {
        for option in [
            "DATA DIRECTORY='/tmp/db'",
            "INDEX DIRECTORY='/tmp/db'",
            "/*!50100 TABLESPACE `app` */",
            "SECONDARY_ENGINE_ATTRIBUTE='{}'",
        ] {
            assert!(check_storage(option).is_err());
        }
        assert!(check_storage("CREATE TABLE `items` (...) ENGINE=InnoDB").is_ok());
    }

    #[test]
    fn exact_scope_and_conflicts() {
        for bad in [
            "", ",", "x,", "a,a", "a,A", "a,MySQL", "sys", "../a", "x.y", "a b", "a`",
        ] {
            assert!(Selection::parse(bad, &[]).is_err(), "{bad}");
        }
        for bad in [
            "",
            "a.x",
            "x,b.x",
            "a.x,b.y,",
            "a.x,b.y,a.x",
            "a.*,b.x",
            "a.x,b.y,c.x",
            "a.x,b.y.z",
            "a.x,b../y",
            "a.x,b.Y`",
        ] {
            assert!(
                Selection::parse("a,b", &["--include-tables".into(), bad.into()]).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn no_fallback_and_no_cross_database_match() {
        let tables = || vec!["shared".into(), "other".into()];
        for flag in ["--include-tables", "--exclude-tables"] {
            let args = [flag.into(), "a.shared,b.other".into(), "--port".into()];
            let (s, tail) = Selection::parse("a,b", &args).unwrap();
            assert_eq!(tail, ["--port"]);
            let (a, b) = if s.include {
                ("shared", "other")
            } else {
                ("other", "shared")
            };
            assert_eq!(s.resolve("a", tables()).unwrap(), [a]);
            assert_eq!(s.resolve("b", tables()).unwrap(), [b]);
            assert!(s.resolve("a", vec!["Shared".into()]).is_err());
            assert!(s
                .resolve("a", vec!["shared".into(), "Shared".into()])
                .is_err());
            assert!(s.resolve("b", vec![]).is_err());
        }
        let args = ["--exclude-tables".into(), "a.shared".into()];
        let (s, _) = Selection::parse("a,b", &args).unwrap();
        assert_eq!(s.resolve("b", tables()).unwrap(), tables());
        assert!(s.resolve("a", vec!["shared".into()]).is_err());
    }
}
