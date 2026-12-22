//! Fresh database restore. Share the verified native reader with resume,
//! never its ledger or its ability to continue a partial restore.
pub(super) mod ddl;
use super::{Backup, Layout, Plan, Result, EXPLICIT, MODE, UTC};
use mysql::{prelude::Queryable, Conn, OptsBuilder, TxOpts};
use std::{collections::BTreeMap, env, path::Path};

pub const HELP: &str = "Usage: myloader-rs DIRECTORY --execute --port PORT (-B | --target-database) NEW_DB [--threads 1..32]
Requires MYLOADER_USER and MYLOADER_PASSWORD on loopback, a trusted immutable sealed native single-database dump and exclusive access to a NEW name. Other databases may exist. No automatic cleanup on failure.";

pub fn run(args: &[String]) -> Result<()> {
    let [dir, execute, p, port, flag, target, extra @ ..] = args else {
        return Err(HELP.into());
    };
    if dir.starts_with('-')
        || execute != "--execute"
        || p != "--port"
        || !matches!(flag.as_str(), "-B" | "--target-database")
    {
        return Err(HELP.into());
    }
    let port = port
        .parse()
        .ok()
        .filter(|&v| v > 0)
        .ok_or("invalid TCP port")?;
    let threads = match extra {
        [] => 1,
        [flag, n] if flag == "--threads" => n
            .parse()
            .ok()
            .filter(|n| (1..=32).contains(n))
            .ok_or("--threads must be 1..32")?,
        _ => return Err(HELP.into()),
    };
    if !myloader_rs::database(target) || target.eq_ignore_ascii_case("_myloader_rs_v1") {
        return Err("invalid or reserved target database".into());
    }
    let dir = Path::new(dir);
    let plan = Plan::scan(dir)?;
    if !plan.is_native() {
        return Err("target database requires sealed native input".into());
    }
    let backup = Backup::new(dir, &plan)?;
    if backup.db.eq_ignore_ascii_case(target) {
        return Err("target must differ from source".into());
    }
    let (create, schemas) = preflight(&backup, &plan, target, check_row)?;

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
    let (mut owner, uuid) = connect(&opts)?;
    // Require direct global visibility even on case-sensitive servers.
    let grants: Vec<String> = sql(owner.query("SHOW GRANTS"))?;
    if !grants.iter().any(|line| {
        line.strip_prefix("GRANT ")
            .and_then(|v| v.split_once(" ON *.* TO "))
            .is_some_and(|(privs, _)| {
                privs
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b == b' ' || b == b',')
                    && privs.split(", ").any(|p| p == "SHOW DATABASES")
            })
    }) {
        return Err("requires direct global SHOW DATABASES".into());
    }
    if sql(owner.query_first::<u8, _>("SELECT GET_LOCK('myloader-rs.restore',0)"))? != Some(1) {
        return Err("restore lock unavailable".into());
    }
    let owner_id = owner.connection_id();
    let collisions = |c: &mut Conn| -> Result<u64> {
        sql(c.exec_first(
            "SELECT COUNT(*) FROM information_schema.schemata WHERE LOWER(schema_name)=LOWER(?)",
            (target,),
        ))?
        .ok_or("missing database inventory".into())
    };
    if collisions(&mut owner)? != 0 {
        return Err("target database already exists".into());
    }
    // Plain CREATE (no IF NOT EXISTS) arbitrates a competing creator.
    sql(owner.exec_drop(create, ()))?;
    if owner.warnings() != 0 || collisions(&mut owner)? != 1 {
        return Err("unexpected database creation result".into());
    }
    let select = format!("USE `{target}`");
    sql(owner.query_drop(&select))?;
    for name in schemas.values() {
        let body = backup.schema(name)?;
        let ddl = body
            .strip_prefix(&format!("{UTC}\n{EXPLICIT}\n"))
            .unwrap_or(&body);
        sql(owner.exec_drop(ddl, ()))?;
        if owner.warnings() != 0 {
            return Err(format!("unexpected DDL warning: {name}"));
        }
    }
    let chunks: BTreeMap<_, _> = backup
        .chunks
        .iter()
        .copied()
        .enumerate()
        .map(|(i, name)| (name, i))
        .collect();
    crate::load_tables(plan.tables(), threads, |_, name| {
        let table = name.split('.').nth(1).unwrap();
        let body = backup.schema(schemas[table])?;
        let layout = Layout::parse(table, &body).ok_or("invalid table layout")?;
        let (mut writer, id) = connect(&opts)?;
        if id != uuid {
            return Err("target server changed".into());
        }
        sql(writer.query_drop(&select))?;
        let mut tx = sql(writer.start_transaction(TxOpts::default()))?;
        let n = backup.rows(chunks[name], &layout, |line| {
            check_row(&layout, line)?;
            sql(tx.query_drop(line))?;
            if tx.affected_rows() != 1 || tx.warnings() != 0 {
                return Err(format!("unexpected INSERT result: {name}"));
            }
            Ok(())
        })?;
        if sql(tx.query_first::<Option<u32>, _>("SELECT IS_USED_LOCK('myloader-rs.restore')"))?
            != Some(Some(owner_id))
        {
            return Err("lost restore lock".into());
        }
        sql(tx.commit())?;
        println!("loaded {target}.{table} ({n} rows)");
        Ok(())
    })?;
    if collisions(&mut owner)? != 1 {
        return Err("target database inventory changed".into());
    }
    println!("restored {} into {target}", backup.db);
    Ok(())
}

type Schemas<'a> = BTreeMap<&'a str, &'a str>;

pub(super) fn preflight<'a>(
    backup: &Backup,
    plan: &'a Plan,
    target: &str,
    validate: fn(&Layout, &str) -> Result<()>,
) -> Result<(String, Schemas<'a>)> {
    let mut schemas = BTreeMap::new();
    let (database, _) = plan.schemas().next().unwrap();
    let create = ddl::database(&backup.schema(database)?, backup.db, target)
        .ok_or("unsupported native database DDL")?;
    for (name, _) in plan.schemas().skip(1) {
        let table = name.split_once('.').unwrap().1.split('-').next().unwrap();
        let body = backup.schema(name)?;
        let sql = body
            .strip_prefix(&format!("{UTC}\n{EXPLICIT}\n"))
            .unwrap_or(&body);
        ddl::table(sql, table).ok_or_else(|| format!("unsupported native table DDL: {name}"))?;
        schemas.insert(table, name);
    }
    backup.walk(plan, 0, |i, layout| {
        backup
            .rows(i, layout, |line| validate(layout, line))
            .map(|_| ())
    })?;

    Ok((create, schemas))
}

fn check_row(layout: &Layout, line: &str) -> Result<()> {
    if layout.row(line) {
        Ok(())
    } else {
        Err("native row does not match schema".into())
    }
}

fn sql<T>(r: mysql::Result<T>) -> Result<T> {
    r.map_err(|_| {
        "MySQL operation failed, inspect target for partial changes before retrying".into()
    })
}

fn connect(opts: &OptsBuilder) -> Result<(Conn, String)> {
    let mut c = sql(Conn::new(opts.clone()))?;
    let (version, uuid): (String, String) =
        sql(c.query_first("SELECT VERSION(),@@server_uuid"))?.ok_or("missing server identity")?;
    if !version.starts_with("8.") || uuid.is_empty() {
        return Err("requires MySQL 8".into());
    }
    for statement in [
        "SET NAMES utf8mb4",
        MODE,
        UTC,
        EXPLICIT,
        "SET SESSION autocommit=1, completion_type=0",
    ] {
        sql(c.query_drop(statement))?;
    }
    Ok((c, uuid))
}
