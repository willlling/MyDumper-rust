//! Append only canonical single-row INSERTs. The session owns both the
//! cooperative restore lock and all table metadata locks until COMMIT.
use super::{remap, stable_ddl, Backup, Layout, Plan, Result, EXPLICIT, MODE, UTC};
use myloader_rs::connection::Connection;
use mysql::{prelude::Queryable, Conn};
use std::{collections::BTreeMap, path::Path};

pub const HELP: &str = "Usage: myloader-rs DIRECTORY --execute --port PORT --append-native
Append a trusted immutable native dump to matching existing InnoDB tables on exclusive loopback MySQL 8.
Requires MYLOADER_USER and MYLOADER_PASSWORD. One transaction. Never retry an unknown commit.";

fn sql<T>(r: mysql::Result<T>) -> Result<T> {
    r.map_err(|e| match e {
        mysql::Error::MySqlError(err) => format!("MySQL error {}", err.code),
        _ => "MySQL connection or protocol error".into(),
    })
}

pub fn run(args: &[String]) -> Result<()> {
    let [dir, execute, port, _, flag] = args else {
        return Err(HELP.into());
    };
    if dir.starts_with('-')
        || execute != "--execute"
        || port != "--port"
        || flag != "--append-native"
    {
        return Err(HELP.into());
    }
    let (connection, _) = Connection::parse(&args[2..4])?;
    let dir = Path::new(dir);
    let plan = Plan::scan(dir)?;
    if !plan.is_native() {
        return Err("append requires a sealed native dump".into());
    }
    let backup = Backup::new(dir, &plan)?;
    let db = backup.db;
    let (database, schemas) = remap::preflight(&backup, &plan, db, check_row)?;
    if backup.chunks.is_empty() {
        return Err("no native data to append".into());
    }

    let mut c = sql(Conn::new(connection.native("MYLOADER")?))?;
    prepare(&mut c, db)?;
    // Use explicit boundaries so a lost COMMIT response cannot trigger a
    // second command from a transaction guard or a misleading rollback log.
    sql(c.query_drop("START TRANSACTION"))?;
    let rows = match load(&mut c, &backup, &plan, &database, schemas) {
        Ok(rows) => rows,
        Err(e) => {
            return Err(if c.query_drop("ROLLBACK").is_ok() {
                format!("{e}. Append rolled back. Check AUTO_INCREMENT before retrying")
            } else {
                format!("{e}. COMMIT not sent. Rollback unconfirmed, verify session termination and target before retrying")
            })
        }
    };
    c.query_drop("COMMIT").map_err(|_| {
        "Append commit outcome unknown. Do not retry. Reconcile the target with the backup first"
    })?;
    println!(
        "Append committed: {rows} rows in {} chunks into {db}",
        backup.chunks.len()
    );
    Ok(())
}

fn check_row(layout: &Layout, line: &str) -> Result<()> {
    if layout.canonical_row(line) {
        Ok(())
    } else {
        Err("invalid native row for append schema".into())
    }
}

fn prepare(c: &mut Conn, db: &str) -> Result<()> {
    let visible = "SELECT IF(VERSION() LIKE '8.%' AND @@partial_revokes=0
        AND @@global.init_connect='' AND LENGTH(CURRENT_USER())-LENGTH(REPLACE(CURRENT_USER(),'@',''))=1
        AND COUNT(DISTINCT privilege_type)=4,1,0)
        FROM information_schema.user_privileges
        WHERE BINARY grantee=CONCAT(CHAR(39),REPLACE(CURRENT_USER(),'@',CONCAT(CHAR(39),'@',CHAR(39))),CHAR(39))
        AND privilege_type IN ('SELECT','REFERENCES','TRIGGER','EVENT')";
    if sql(c.query_first::<u8, _>(visible))? != Some(1) {
        return Err("append requires MySQL 8, empty init_connect, no partial revokes and direct global SELECT, REFERENCES, TRIGGER and EVENT".into());
    }
    if sql(c.query_first::<u8, _>("SELECT GET_LOCK('myloader-rs.restore',0)"))? != Some(1) {
        return Err("restore lock unavailable".into());
    }
    for statement in [
        "SET NAMES utf8mb4", MODE, UTC, EXPLICIT,
        "SET SESSION autocommit=1, completion_type=0, sql_quote_show_create=1, foreign_key_checks=1, unique_checks=1, lock_wait_timeout=10, innodb_lock_wait_timeout=10",
        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
        &format!("USE `{db}`"),
    ] {
        sql(c.query_drop(statement))?;
    }
    // On versions supporting generated invisible primary keys, never let
    // the server hide one from SHOW CREATE or information_schema.
    if sql(c.query_first::<(String, String), _>(
        "SHOW VARIABLES LIKE 'show_gipk_in_create_table_and_information_schema'",
    ))?
    .is_some()
    {
        sql(c.query_drop("SET SESSION show_gipk_in_create_table_and_information_schema=ON"))?;
    }
    Ok(())
}

fn load(
    c: &mut Conn,
    b: &Backup,
    plan: &Plan,
    database: &str,
    schemas: BTreeMap<&str, &str>,
) -> Result<u64> {
    let db = b.db;
    for table in schemas.keys() {
        let base = "SELECT 1 FROM information_schema.tables
            WHERE BINARY table_schema=? AND BINARY table_name=?
            AND table_type='BASE TABLE' AND engine='InnoDB'";
        if sql(c.exec_first::<u8, _, _>(base, (db, table)))? != Some(1) {
            return Err(format!("missing or unsupported append table: {table}"));
        }
        // Acquire transaction-duration MDL before inspecting definitions.
        sql(c.query_drop(format!("SELECT * FROM `{table}` LIMIT 0")))?;
    }
    let unsupported = "SELECT
        EXISTS(SELECT 1 FROM information_schema.triggers WHERE trigger_schema=?) OR
        EXISTS(SELECT 1 FROM information_schema.routines WHERE routine_schema=?) OR
        EXISTS(SELECT 1 FROM information_schema.events WHERE event_schema=?) OR
        EXISTS(SELECT 1 FROM information_schema.views WHERE table_schema=?) OR
        EXISTS(SELECT 1 FROM information_schema.key_column_usage WHERE referenced_table_name IS NOT NULL
            AND (table_schema=? OR referenced_table_schema=?))";
    if sql(c.exec_first::<u8, _, _>(unsupported, (db, db, db, db, db, db)))? != Some(0) {
        return Err("unexpected trigger, routine, event, view or foreign key".into());
    }
    let (name, ddl): (String, String) =
        sql(c.query_first(format!("SHOW CREATE DATABASE `{db}`")))?.ok_or("missing database")?;
    if name != db || ddl != database {
        return Err("append database definition mismatch".into());
    }
    for (table, file) in schemas {
        let body = b.schema(file)?;
        let expected = body
            .strip_prefix(&format!("{UTC}\n{EXPLICIT}\n"))
            .unwrap_or(&body);
        let (name, ddl): (String, String) =
            sql(c.query_first(format!("SHOW CREATE TABLE `{table}`")))?.ok_or("missing table")?;
        if name != table || stable_ddl(&ddl) != stable_ddl(expected) {
            return Err(format!("append definition mismatch: {table}"));
        }
        if sql(c.exec_first::<u8, _, _>(
            "SELECT COALESCE(MIN(FIND_IN_SET('insert',privileges)>0),0) FROM information_schema.columns
            WHERE BINARY table_schema=? AND BINARY table_name=?",
            (db, table),
        ))? != Some(1)
        {
            return Err(format!("missing INSERT privilege: {table}"));
        }
    }
    let mut rows = 0;
    b.walk(plan, 0, |i, layout| {
        rows += b.rows(i, layout, |line| {
            check_row(layout, line)?;
            sql(c.query_drop(line)).map_err(|e| format!("{}: {e}", b.chunks[i]))?;
            if c.affected_rows() != 1 || c.warnings() != 0 {
                return Err(format!("unexpected INSERT result: {}", b.chunks[i]));
            }
            Ok(())
        })?;
        Ok(())
    })?;
    Ok(rows)
}
