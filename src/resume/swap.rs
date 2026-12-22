//! Single-session cutover. Nothing in this module retries or removes objects.
use super::{
    remap::ddl,
    verify::{field, native_row, Bag},
    Backup, Layout, Plan, Result, EXPLICIT, MODE, UTC,
};
use myloader_rs::{database, identifier};
use mysql::{prelude::Queryable, Conn, OptsBuilder, TxOpts, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::Path,
};

pub const HELP: &str = "myloader-rs DIRECTORY --execute --socket PATH --confirm-target UUID ACCOUNT DB --exclusive --replace-tables LIVE:STAGE:KEEP[,LIVE:STAGE:KEEP...]
Trusted immutable native input only. Freeze all access, DDL and grants. Same-schema copies inherit schema/global access. Inspect manually on failure, never retry blindly. See docs/swap.md.";

struct Swap<'a> {
    live: &'a str,
    stage: &'a str,
    keep: &'a str,
}

fn list(input: &str) -> Result<Vec<Swap<'_>>> {
    let mut seen = BTreeSet::new();
    input
        .split(',')
        .map(|item| {
            let mut names = item.split(':');
            let [Some(live), Some(stage), Some(keep), None] = std::array::from_fn(|_| names.next())
            else {
                return Err(HELP.into());
            };
            for name in [live, stage, keep] {
                if !identifier(name) || name != name.to_ascii_lowercase() || !seen.insert(name) {
                    return Err("expected distinct lowercase table names".into());
                }
            }
            Ok(Swap { live, stage, keep })
        })
        .collect()
}

fn sql<T>(result: mysql::Result<T>) -> Result<T> {
    result.map_err(|_| "MySQL operation failed, inspect staging objects".into())
}

fn check(c: &mut Conn, query: &str, reason: &str) -> Result<()> {
    if sql(c.query_first::<u8, _>(query))? != Some(1) || c.warnings() != 0 {
        return Err(reason.into());
    }
    Ok(())
}

// Require direct global inventory access. An empty filtered information_schema
// or a grant to a role cannot establish absence of dependencies.
fn guard(c: &mut Conn, uuid: &str, account: &str, db: &str) -> Result<()> {
    let identity: Option<(String, String, String)> =
        sql(c.query_first("SELECT @@server_uuid,CURRENT_USER(),DATABASE()"))?;
    if identity != Some((uuid.into(), account.into(), db.into())) {
        return Err("target identity mismatch".into());
    }
    check(
        c,
        "SELECT (VERSION() LIKE '8.0.%' OR VERSION() LIKE '8.4.%')
 AND @@version_comment LIKE 'MySQL Community Server%'
 AND (0 /*!80030 + @@session.sql_generate_invisible_primary_key */) = 0 AND @@skip_networking AND NOT @@log_bin AND NOT @@partial_revokes
 AND @@global.init_connect='' AND CURRENT_ROLE()='NONE'
 AND IS_USED_LOCK('myloader-rs.restore')=CONNECTION_ID()",
        "requires isolated MySQL 8.0/8.4 Community and exclusive restore lock",
    )?;
    let grants: Vec<String> = sql(c.query("SHOW GRANTS"))?;
    if !grants.iter().any(|line| {
        line.strip_prefix("GRANT ")
            .and_then(|s| s.split_once(" ON *.* TO "))
            .is_some_and(|(p, _)| {
                p.bytes()
                    .all(|b| b.is_ascii_uppercase() || b == b' ' || b == b',')
                    && [
                        "SELECT",
                        "SHOW DATABASES",
                        "PROCESS",
                        "SHOW VIEW",
                        "EVENT",
                        "TRIGGER",
                        "CREATE",
                        "ALTER",
                        "INSERT",
                        "DROP",
                    ]
                    .iter()
                    .all(|need| p.split(", ").any(|v| v == *need))
            })
    }) {
        return Err("missing direct global privileges".into());
    }
    // Even with binlogging disabled MySQL reports the internal GTID
    // compression worker as a foreground session.
    check(
        c,
        "SELECT @@performance_schema AND COUNT(*)=1 AND MAX(processlist_id)=CONNECTION_ID()
         FROM performance_schema.threads WHERE type='FOREGROUND'
         AND name<>'thread/sql/compress_gtid_table' AND processlist_id>0",
        "other sessions present or missing session inventory",
    )?;
    check(
        c,
        "SELECT COUNT(*)=1 AND MAX(CAST(schema_name AS BINARY))=CAST(DATABASE() AS BINARY)
         FROM information_schema.schemata WHERE LOWER(schema_name)=DATABASE()",
        "ambiguous target database",
    )?;
    check(
        c,
        "SELECT NOT EXISTS(SELECT 1 FROM mysql.tables_priv WHERE LOWER(Db)=DATABASE())
 AND NOT EXISTS(SELECT 1 FROM mysql.columns_priv WHERE LOWER(Db)=DATABASE())",
        "table or column grants present",
    )?;
    // Reject even indirect references through arbitrary stored SQL.
    for (view, col) in [
        ("views", "table_schema"),
        ("triggers", "trigger_schema"),
        ("routines", "routine_schema"),
        ("events", "event_schema"),
    ] {
        check(
            c,
            &format!("SELECT NOT EXISTS(SELECT 1 FROM information_schema.{view}
             WHERE CAST({col} AS BINARY) NOT IN ('mysql','sys','information_schema','performance_schema'))"),
            "user views, triggers, routines or events present",
        )?;
    }
    check(
        c,
        "SELECT NOT EXISTS(SELECT 1 FROM information_schema.view_table_usage WHERE LOWER(table_schema)=DATABASE())",
        "dependent view",
    )?;
    check(
        c,
        "SELECT NOT EXISTS(SELECT 1 FROM information_schema.key_column_usage
         WHERE referenced_table_name IS NOT NULL AND
         (LOWER(table_schema)=DATABASE() OR LOWER(referenced_table_schema)=DATABASE()))",
        "foreign key dependency",
    )?;
    Ok(())
}

fn definition(c: &mut Conn, name: &str) -> Result<String> {
    let (_, body): (String, String) =
        sql(c.query_first(format!("SHOW CREATE TABLE `{name}`")))?.ok_or("missing table")?;
    ddl::table(&body, name).ok_or_else(|| format!("requires simple InnoDB table: {name}"))?;
    Ok(body)
}

fn inventory(c: &mut Conn) -> Result<Vec<String>> {
    sql(c.query(
        "SELECT table_name FROM information_schema.tables WHERE LOWER(table_schema)=DATABASE()",
    ))
}

fn check_row(layout: &Layout, line: &str) -> Result<()> {
    layout
        .row(line)
        .then_some(())
        .ok_or("invalid native row or column order".into())
}

fn preflight<'a>(backup: &Backup, plan: &'a Plan) -> Result<BTreeMap<&'a str, &'a str>> {
    let mut schemas = BTreeMap::new();
    for (file, schema) in plan.schemas() {
        let body = backup.schema(file)?;
        if schema.is_none() {
            ddl::database(&body, backup.db, backup.db).ok_or("unsupported database DDL")?;
        } else {
            let table = file.split_once('.').unwrap().1.split('-').next().unwrap();
            let ddl = body
                .strip_prefix(&format!("{UTC}\n{EXPLICIT}\n"))
                .unwrap_or(&body);
            ddl::table(ddl, table).ok_or_else(|| format!("unsupported table DDL: {table}"))?;
            schemas.insert(table, file);
        }
    }
    backup.walk(plan, 0, |i, layout| {
        backup
            .rows(i, layout, |line| check_row(layout, line))
            .map(|_| ())
    })?;
    Ok(schemas)
}

fn stage(c: &mut Conn, b: &Backup, s: &Swap, file: &str, indices: &[usize]) -> Result<String> {
    let body = b.schema(file)?;
    let layout = Layout::parse(s.live, &body).ok_or("unsupported layout")?;
    let ddl = body
        .strip_prefix(&format!("{UTC}\n{EXPLICIT}\n"))
        .unwrap_or(&body);
    let create = ddl.replacen(
        &format!("CREATE TABLE `{}`", s.live),
        &format!("CREATE TABLE `{}`", s.stage),
        1,
    );
    sql(c.exec_drop(&create, ()))?;
    if c.warnings() != 0 || definition(c, s.stage)? != create {
        return Err("unexpected staging DDL".into());
    }
    let from = format!("INSERT INTO `{}` ", s.live);
    let to = format!("INSERT INTO `{}` ", s.stage);
    for &i in indices {
        let mut tx = sql(c.start_transaction(TxOpts::default()))?;
        b.rows(i, &layout, |line| {
            check_row(&layout, line)?;
            let values = line.strip_prefix(&from).ok_or("wrong INSERT target")?;
            sql(tx.query_drop(format!("{to}{values}")))?;
            if tx.affected_rows() != 1 || tx.warnings() != 0 {
                return Err("unexpected staging INSERT".into());
            }
            Ok(())
        })?;
        sql(tx.commit())?;
    }
    for col in &layout.json {
        myloader_rs::native::check_json(c, b.db, s.stage, col)?
    }
    // Fix both multisets before selecting the salt. Read stored bytes through
    // the text protocol, independent of INSERT counts and conversion rules.
    let salt: Vec<u8> = sql(c.query_first("SELECT RANDOM_BYTES(32)"))?.ok_or("missing salt")?;
    let seed = Sha256::new_with_prefix(salt);
    sql(c.query_drop("SET character_set_results=binary"))?;
    let rows = sql(c.query_iter(format!("SELECT * FROM `{}`", s.stage)))?;
    let cols = rows
        .columns()
        .as_ref()
        .iter()
        .map(|col| col.name_str().into_owned())
        .collect::<Vec<_>>()
        .join("`,`");
    let prefix = format!("{from}(`{cols}`) VALUES (");
    let mut actual = Bag::default();
    for result in rows {
        let mut row = seed.clone();
        for v in sql(result)?.unwrap() {
            match v {
                Value::NULL => field(&mut row, None),
                Value::Bytes(bytes) => field(&mut row, Some(&bytes)),
                _ => return Err("unexpected stored value".into()),
            }
        }
        actual.add(row)?;
    }
    sql(c.query_drop("SET character_set_results=utf8mb4"))?;
    let mut expected = Bag::default();
    for &i in indices {
        b.rows(i, &layout, |line| {
            expected.add(native_row(&seed, line, &prefix)?)
        })?;
    }
    if actual != expected || definition(c, s.stage)? != create {
        return Err(format!("staging verification failed: {}", s.stage));
    }
    Ok(ddl.to_owned())
}

fn renamed(ddl: &str, name: &str) -> String {
    format!(
        "CREATE TABLE `{name}`{}",
        ddl.splitn(3, '`').nth(2).unwrap()
    )
}

pub fn run(args: &[String]) -> Result<()> {
    let [dir, execute, socket, path, confirm, uuid, account, db, exclusive, replace, input] = args
    else {
        return Err(HELP.into());
    };
    if dir.starts_with('-')
        || execute != "--execute"
        || socket != "--socket"
        || !Path::new(path).is_absolute()
        || confirm != "--confirm-target"
        || !database(db)
        || db != &db.to_ascii_lowercase()
        || exclusive != "--exclusive"
        || replace != "--replace-tables"
    {
        return Err(HELP.into());
    }
    let swaps = list(input)?;
    let plan = Plan::scan(Path::new(dir))?;
    if !plan.is_native() {
        return Err("sealed native input required".into());
    }
    let b = Backup::new(Path::new(dir), &plan)?;
    if b.db != db {
        return Err("database mismatch".into());
    }
    let schemas = preflight(&b, &plan)?;
    for s in &swaps {
        if !schemas.contains_key(s.live)
            || schemas
                .keys()
                .any(|key| key.eq_ignore_ascii_case(s.stage) || key.eq_ignore_ascii_case(s.keep))
        {
            return Err("missing source or reserved name in backup".into());
        }
    }
    let opts = OptsBuilder::new()
        .socket(Some(path.clone()))
        .prefer_socket(false)
        .db_name(Some(db.clone()))
        .user(Some(
            env::var("MYLOADER_USER").map_err(|_| "missing MYLOADER_USER")?,
        ))
        .pass(Some(
            env::var("MYLOADER_PASSWORD").map_err(|_| "missing MYLOADER_PASSWORD")?,
        ));
    let mut c = sql(Conn::new(opts))?;
    for stmt in [
        "SET NAMES utf8mb4",
        MODE,
        UTC,
        EXPLICIT,
        "SET SESSION autocommit=1, completion_type=0, lock_wait_timeout=5, sql_quote_show_create=1",
    ] {
        sql(c.query_drop(stmt))?
    }
    check(
        &mut c,
        "SELECT GET_LOCK('myloader-rs.restore',0)",
        "restore lock unavailable",
    )?;
    guard(&mut c, uuid, account, db)?;
    let names = inventory(&mut c)?;
    let mut original = BTreeMap::new();
    let mut incoming = BTreeMap::new();
    let mut pairs = Vec::new();
    for s in &swaps {
        if !names.iter().any(|n| n == s.live)
            || names
                .iter()
                .any(|n| n != s.live && n.eq_ignore_ascii_case(s.live))
            || names
                .iter()
                .any(|n| n.eq_ignore_ascii_case(s.stage) || n.eq_ignore_ascii_case(s.keep))
        {
            return Err("missing live table or occupied destination".into());
        }
        original.insert(s.live, definition(&mut c, s.live)?);
        pairs.push(format!(
            "`{}` TO `{}`, `{}` TO `{}`",
            s.live, s.keep, s.stage, s.live
        ));
    }
    let rename = format!("RENAME TABLE {}", pairs.join(", "));
    eprintln!("Target {uuid} {account} {db}. Schema/global privileges cover all copies. No automatic cleanup. Planned: {rename}");
    let mut chunks: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (i, file) in b.chunks.iter().enumerate() {
        chunks
            .entry(file.split('.').nth(1).unwrap())
            .or_default()
            .push(i)
    }
    for s in &swaps {
        incoming.insert(
            s.live,
            stage(
                &mut c,
                &b,
                s,
                schemas[s.live],
                chunks.entry(s.live).or_default(),
            )?,
        );
    }
    guard(&mut c, uuid, account, db)?;
    for s in &swaps {
        if definition(&mut c, s.live)? != original[s.live]
            || definition(&mut c, s.stage)? != renamed(&incoming[s.live], s.stage)
        {
            return Err("DDL changed before switch".into());
        }
    }
    eprintln!("Submitting one atomic RENAME. If interrupted, outcome unknown. Do not retry. Inspect all names and rows.");
    c.query_drop(rename)
        .map_err(|_| "RENAME outcome unknown. Do not retry. Inspect all names and rows.")?;
    eprintln!("RENAME acknowledged. Originals retained. Do not retry if verification fails.");
    for s in &swaps {
        if definition(&mut c, s.live)? != incoming[s.live]
            || definition(&mut c, s.keep)? != renamed(&original[s.live], s.keep)
        {
            return Err("post-switch DDL mismatch".into());
        }
        println!(
            "Replaced {db}.{}, original retained as {db}.{}",
            s.live, s.keep
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_an_exact_disjoint_list() {
        assert_eq!(list("a:s1:o1,b:s2:o2").unwrap().len(), 2);
        for invalid in [
            "",
            "a",
            "a:s",
            "a:s:o,",
            "a::o",
            "a:s:o:x",
            "a:a:o",
            "a:s:o,b:o:c",
            "a:s:o,a:t:p",
            "a:s:o,A:t:p",
            "db.a:s:o",
            "a:`s`:o",
            "a:s:*",
        ] {
            assert!(list(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn rename_preserves_identifiers_and_comments_in_body() {
        let body = " (\n  `a` int COMMENT 'keep `a`'\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4";
        assert_eq!(
            renamed(&format!("CREATE TABLE `a`{body}"), "saved"),
            format!("CREATE TABLE `saved`{body}")
        );
    }
}
