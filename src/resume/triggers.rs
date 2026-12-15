//! Serial, non-resumable restore. No ledger and no triggers during replay.
use super::{databases, Backup, Result, EXPLICIT, MODE, UTC};
use myloader_rs::{connection::Connection, triggers};
use mysql::{prelude::Queryable, Conn};
use std::path::Path;

fn sql<T>(r: mysql::Result<T>) -> Result<T> {
    r.map_err(|_| "trigger restore failed; check server settings and privileges".into())
}

pub fn run(args: &[String]) -> Result<()> {
    let [dir, opts @ .., flag] = args else {
        return Err("expected DIRECTORY ... --triggers".into());
    };
    if dir.starts_with('-') || flag != "--triggers" {
        return Err("invalid --triggers command".into());
    }
    let connection = match opts {
        [] => None,
        [dry] if dry == "--dry-run" => None,
        [exec, rest @ ..] if exec == "--execute" => {
            let (connection, extra) = Connection::parse(rest)?;
            if !extra.is_empty() {
                return Err("incompatible trigger options".into());
            }
            Some(connection)
        }
        _ => return Err("incompatible trigger options".into()),
    };
    let dir = Path::new(dir);
    let (plan, set) = triggers::scan(dir)?;
    let b = Backup::new(dir, &plan)?;
    b.walk(&plan, 0, |i, layout| {
        b.rows(i, layout, |row| {
            if !layout.row(row) {
                return Err("invalid trigger row layout".into());
            }
            Ok(())
        })
        .map(|_| ())
    })?;
    println!("verified trigger manifest, definitions and native rows");
    let Some(connection) = connection else {
        return Ok(());
    };
    let mut c = sql(Conn::new(connection.native("MYLOADER")?))?;
    if sql(c.query_first::<u8, _>("SELECT GET_LOCK('myloader-rs.restore',0)"))? != Some(1) {
        return Err("restore lock unavailable".into());
    }
    set.preflight(&mut c)?;
    if !databases(&mut c)?.is_empty() {
        return Err("requires empty trigger target".into());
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
        b.create_tables(&mut c, &plan)?;
        b.walk(&plan, 0, |i, layout| {
            b.rows(i, layout, |line| {
                sql(c.query_drop(line))?;
                if c.affected_rows() != 1 || c.warnings() != 0 {
                    return Err("unexpected trigger backup INSERT result".into());
                }
                Ok(())
            })?;
            Ok(())
        })?;
        set.install(&mut c)
    };
    restore().map_err(|e| format!("{e}. Discard the partial target before retrying"))
}
