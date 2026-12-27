//! Serial, non-resumable restore. No ledger and no triggers during replay.
use super::{databases, verify, Backup, Result, EXPLICIT, MODE, UTC};
use myloader_rs::{connection::Connection, foreign::VISIBLE, triggers};
use mysql::{prelude::Queryable, Conn};
use std::path::Path;

fn sql<T>(r: mysql::Result<T>) -> Result<T> {
    r.map_err(|_| "staged restore failed; check connection, server settings and privileges".into())
}

pub fn run(args: &[String]) -> Result<()> {
    let [dir, opts @ .., flag] = args else {
        return Err("expected DIRECTORY ... --triggers or --objects".into());
    };
    let objects = flag == "--objects";
    if dir.starts_with('-') || (!objects && flag != "--triggers") {
        return Err("invalid staged restore command".into());
    }
    let connection = match opts {
        [] => None,
        [dry] if dry == "--dry-run" => None,
        [exec, rest @ ..] if exec == "--execute" => {
            let (connection, extra) = Connection::parse(rest)?;
            if !extra.is_empty() {
                return Err("incompatible staged restore options".into());
            }
            Some(connection)
        }
        _ => return Err("incompatible staged restore options".into()),
    };
    let dir = Path::new(dir);
    let triggers::Archive {
        plan,
        triggers: set,
        staged,
    } = triggers::scan(dir, objects)?;
    if let Some((keys, views)) = &staged {
        println!("{} deferred foreign keys", keys.alters().count());
        views.describe();
    }
    let b = Backup::new(dir, &plan)?;
    b.walk(&plan, 0, |i, layout| {
        b.rows(i, layout, |row| {
            let valid = if objects {
                layout.canonical_row(row)
            } else {
                layout.row(row)
            };
            if !valid {
                return Err(format!("invalid row layout in {}", b.chunks[i]));
            }
            Ok(())
        })
        .map(|_| ())
    })?;
    println!("verified {flag} manifest, definitions and native rows");
    let Some(connection) = connection else {
        return Ok(());
    };
    let mut c = sql(Conn::new(connection.native("MYLOADER")?))?;
    if sql(c.query_first::<u8, _>("SELECT GET_LOCK('myloader-rs.restore',0)"))? != Some(1) {
        return Err("restore lock unavailable".into());
    }
    set.preflight(&mut c)?;
    if let Some((_, views)) = &staged {
        if sql(c.query_first::<u8, _>(VISIBLE))? != Some(1) {
            return Err(
                "objects require direct global SELECT and REFERENCES and case-sensitive names"
                    .into(),
            );
        }
        if sql(c.query_first::<u8, _>(
            "SELECT 0 /*!80030 + @@SESSION.sql_generate_invisible_primary_key */",
        ))? != Some(0)
        {
            return Err("disable automatic invisible primary keys".into());
        }
        views.preflight(|stmt| Ok(sql(c.query_first::<String, _>(stmt))?.unwrap_or_default()))?;
    }
    if !databases(&mut c)?.is_empty() {
        return Err("requires empty staged restore target".into());
    }
    for setting in [
        "SET SESSION autocommit=1,completion_type=0",
        "SET NAMES utf8mb4",
        MODE,
        UTC,
        EXPLICIT,
    ] {
        sql(c.query_drop(setting))?;
    }
    let mut restore = || {
        if let Some((keys, _)) = &staged {
            sql(c.query_drop("SET SESSION foreign_key_checks=1,unique_checks=1"))?;
            for (name, db) in plan.schemas() {
                if db.is_none() {
                    c.exec_drop(b.schema(name)?, ())
                        .map_err(|_| format!("cannot create database from {name}"))?;
                    sql(c.query_drop(format!("USE `{}`", b.db)))?;
                } else {
                    // Only the closed, validated base DDL. No constraint is active yet.
                    let ddl = keys.schemas[name]
                        .strip_prefix(MODE)
                        .and_then(|s| s.strip_suffix(";\n"))
                        .ok_or("missing object DDL")?;
                    c.exec_drop(ddl, ())
                        .map_err(|_| format!("cannot create base table from {name}"))?;
                }
            }
        } else {
            b.create_tables(&mut c, &plan)?;
        }
        let mut loaded = std::collections::BTreeMap::new();
        b.walk(&plan, 0, |i, layout| {
            let n = b.rows(i, layout, |line| {
                if objects && !layout.canonical_row(line) {
                    return Err("invalid object row".into());
                }
                c.query_drop(line)
                    .map_err(|_| format!("row load failed in {}", b.chunks[i]))?;
                if c.affected_rows() != 1 || c.warnings() != 0 {
                    return Err("unexpected staged INSERT result".into());
                }
                Ok(())
            })?;
            let table = b.chunks[i].split('.').nth(1).unwrap();
            loaded.entry(table).or_insert_with(Vec::new).push((i, n));
            Ok(())
        })?;
        if let Some((keys, views)) = &staged {
            keys.install(&mut c)?;
            sql(c.query_drop("SET SESSION sql_quote_show_create=1"))?;
            for (name, _) in plan.schemas().skip(1) {
                let table = name.split_once('.').unwrap().1.split('-').next().unwrap();
                let (_, actual): (String, String) =
                    sql(c.query_first(format!("SHOW CREATE TABLE `{}`", table)))?
                        .ok_or("missing restored table")?;
                if actual != b.schema(name)? {
                    return Err(format!("restored definition mismatch for {table}"));
                }
                verify::table(
                    &mut c,
                    &b,
                    table,
                    name,
                    loaded.get(table).map_or(&[], Vec::as_slice),
                )?;
            }
            println!("verified table definitions and historical rows");
            views.install(&mut c)?;
        }
        set.install(&mut c)
    };
    restore().map_err(|e| format!("{e}. Discard the partial target before retrying"))
}
