//! Only the canonical data grammar emitted by mydumper-rs. No general SQL parsing.
mod temporal;
use super::{input, Plan, Target};
use myloader_rs::identifier;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::{collections::BTreeMap, path::Path};
use temporal::{Column, Columns};

const MODE: &str = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';\n";
const MAX_ROWS: usize = 512;
const MAX_BATCH: usize = 512 * 1024;
pub const MAX_LINE: usize = 16 * 1024 * 1024;

const UTC: &str = "SET SESSION time_zone='+00:00';\n";
type Schemas<'a> = BTreeMap<(&'a str, &'a str), &'a str>;

// Retain only paths. Even with many wide tables, column metadata lives
// for one table at a time during validation and one per active worker.
pub fn preflight<'a>(
    dir: &Path,
    plan: &'a Plan,
    spatial_only: bool,
) -> Result<Schemas<'a>, String> {
    let mut schemas = Schemas::new();
    let mut groups = BTreeMap::new();
    for (db, files) in plan.tables() {
        groups.insert((db, table_name(files[0])?), files);
    }
    for (name, db) in plan.schemas() {
        let Some(db) = db else {
            if spatial_only {
                continue;
            }
            // Database files never have temporal session directives.
            let prefix = format!("{MODE}CREATE DATABASE `");
            let mut buf = vec![0; prefix.len()];
            input(&dir.join(name))
                .and_then(|mut r| r.read_exact(&mut buf))
                .map_err(|e| format!("{name}: {e}"))?;
            if buf != prefix.as_bytes() {
                return Err(format!("{name}: invalid native database header"));
            }
            continue;
        };
        let table = name
            .split_once('.')
            .and_then(|(_, tail)| tail.split_once("-schema"))
            .map(|(t, _)| t)
            .ok_or("invalid table schema")?;
        let files = groups.remove(&(db, table));
        let spatial = input(&dir.join(name))
            .and_then(has_spatial)
            .map_err(|e| format!("{name}: {e}"))?;
        if spatial_only && !spatial {
            continue;
        }
        let columns = read_schema(dir, name, table)?;
        let mut ddl = String::new();
        let validate = if spatial {
            input(&dir.join(name))
                .and_then(|r| r.take(MAX_LINE as u64 + 1).read_to_string(&mut ddl))
                .map_err(|e| format!("{name}: {e}"))?;
            Some(
                super::resume::spatial_rows(table, &ddl)
                    .ok_or_else(|| format!("{name}: invalid native schema"))?,
            )
        } else {
            None
        };
        if !columns.is_empty() {
            schemas.insert((db, table), name);
        }
        let batch = Batch {
            table,
            limit: MAX_LINE - 256,
            columns,
        };
        if let Some(files) = files {
            let mode = if spatial_only { "spatial" } else { "batch" };
            for file in files {
                input(&dir.join(file))
                    .and_then(|r| {
                        batch.copy_checked(r, io::sink(), |line| {
                            validate.as_ref().is_none_or(|check| check(line))
                        })
                    })
                    .map_err(|e| format!("{file}: {mode} preflight: {e}"))?;
            }
        }
    }
    if !groups.is_empty() {
        return Err("missing native table schema".into());
    }
    Ok(schemas)
}

// Ordinary restore streams trusted SQL. Only spatial tables need the
// bounded native parser on this path. Inspect canonical SHOW CREATE lines.
fn has_spatial(reader: impl Read) -> io::Result<bool> {
    let mut input = BufReader::new(reader);
    let mut prefix = Vec::new();
    loop {
        // 64-byte native identifier plus quoting, whitespace and type.
        prefix.clear();
        if input.by_ref().take(128).read_until(b'\n', &mut prefix)? == 0 {
            return Ok(false);
        }
        if String::from_utf8_lossy(&prefix)
            .strip_prefix("  `")
            .and_then(|s| s.split_once("` "))
            .and_then(|(_, spec)| spec.split_whitespace().next())
            .is_some_and(|ty| myloader_rs::spatial::Spatial::recognized(ty.trim_end_matches(',')))
        {
            return Ok(true);
        }
        if !prefix.ends_with(b"\n") {
            input.skip_until(b'\n')?;
        }
    }
}

fn read_schema(dir: &Path, name: &str, table: &str) -> Result<Columns, String> {
    input(&dir.join(name))
        .and_then(|r| temporal::schema(r, table))
        .map_err(|_| format!("{name}: invalid native schema or temporal header"))
}

fn table_name(name: &str) -> Result<&str, String> {
    name.split('.')
        .nth(1)
        .filter(|t| identifier(t))
        .ok_or_else(|| "invalid table".into())
}

pub struct Batch<'a> {
    table: &'a str,
    limit: usize,
    columns: Columns,
}

impl<'a> Batch<'a> {
    pub fn check(
        target: &Target,
        db: &str,
        name: &'a str,
        dir: &Path,
        schemas: &Schemas,
    ) -> Result<Self, String> {
        let table = table_name(name)?;
        let columns = match schemas.get(&(db, table)) {
            Some(schema) => read_schema(dir, schema, table)?,
            None => Columns::default(),
        };
        let result = target
            .client()
            .arg(format!("--database={db}"))
            .arg(format!(
                "--execute=SELECT @@max_allowed_packet FROM information_schema.tables
                WHERE BINARY table_schema=BINARY DATABASE() AND BINARY table_name='{table}'
                AND table_type='BASE TABLE' AND engine='InnoDB' AND @@autocommit=1"
            ))
            .stdout(std::process::Stdio::piped())
            .output()
            .map_err(|e| format!("{name}: {e}"))?;
        let packet = std::str::from_utf8(&result.stdout)
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&n| result.status.success() && n >= 1024)
            .ok_or_else(|| format!("{name}: expected InnoDB, autocommit and valid packet limit"))?;
        // Leave room for COM_QUERY framing and attributes.
        Ok(Self {
            table,
            columns,
            limit: packet.min(MAX_LINE) - 256,
        })
    }

    pub fn copy(&self, input: impl Read, out: impl Write) -> io::Result<u64> {
        self.copy_checked(input, out, |_| true)
    }

    fn copy_checked(
        &self,
        input: impl Read,
        mut out: impl Write,
        check: impl Fn(&str) -> bool,
    ) -> io::Result<u64> {
        let mut input = BufReader::new(input);
        let mut line = String::new();
        let mut statement = String::new();
        let mut rows = 0;
        let mut bytes = 0;
        let start = format!("INSERT INTO `{}` (", self.table);
        loop {
            line.clear();
            let n = input
                .by_ref()
                .take(self.limit as u64 + 1)
                .read_line(&mut line)?;
            if n == 0 {
                break;
            }
            if n > self.limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "native row exceeds packet or line limit",
                ));
            }
            let header = if bytes == 0 {
                Some(MODE)
            } else if bytes == MODE.len() as u64 && temporal::needs_utc(&self.columns) {
                Some(UTC)
            } else {
                None
            };
            if let Some(expected) = header {
                if line != expected {
                    return Err(invalid());
                }
                out.write_all(expected.as_bytes())?;
            } else {
                if !line.strip_suffix('\n').is_some_and(&check) {
                    return Err(invalid());
                }
                let (prefix, tuple) = parse(&line, &start, &self.columns).ok_or_else(invalid)?;
                if rows > 0
                    && (rows == MAX_ROWS
                        || !statement.starts_with(prefix)
                        || statement.len() + 1 + tuple.len() + 2 > self.limit.min(MAX_BATCH))
                {
                    writeln!(out, "{statement};")?;
                    statement.clear();
                    rows = 0;
                }
                if rows == 0 {
                    statement.push_str(prefix);
                } else {
                    statement.push(',');
                }
                statement.push_str(tuple);
                rows += 1;
            }
            bytes += n as u64;
        }
        if rows == 0 {
            return Err(invalid());
        }
        writeln!(out, "{statement};")?;
        Ok(bytes)
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "expected native header and complete single-row INSERTs",
    )
}

fn parse<'a>(line: &'a str, start: &str, typed: &Columns) -> Option<(&'a str, &'a str)> {
    let sql = line.strip_suffix(";\n")?;
    let (columns, tuple) = sql.strip_prefix(start)?.split_once(") VALUES ")?;
    if typed.writable.as_ref().is_some_and(|list| list != columns) {
        return None;
    }
    let typed = &typed.typed;
    let mut values = tuple.strip_prefix('(')?.strip_suffix(')')?;
    let mut seen = std::collections::BTreeSet::new();
    for (i, column) in columns.split(',').enumerate() {
        let name = column.strip_prefix('`')?.strip_suffix('`')?;
        if !identifier(name) {
            return None;
        }
        if i > 0 {
            values = values.strip_prefix(',')?;
        }
        values = if let Some(field) = typed.get(name) {
            if !seen.insert(name) {
                return None;
            }
            let end = values.find(',').unwrap_or(values.len());
            let (token, rest) = values.split_at(end);
            let valid = match field {
                Column::Native(native) => native.accepts(token),
                Column::Temporal(time) => {
                    token == "NULL"
                        || token
                            .strip_prefix('\'')
                            .and_then(|v| v.strip_suffix('\''))
                            .is_some_and(|v| time.valid(v))
                }
            };
            if !valid {
                return None;
            }
            rest
        } else {
            literal(values)?
        };
    }
    (values.is_empty() && seen.len() == typed.len())
        .then(|| (&sql[..sql.len() - tuple.len()], tuple))
}

// Consume one whole token before accepting a separator. Non-temporal strings are always hex.
fn literal(s: &str) -> Option<&str> {
    if let Some(rest) = s.strip_prefix("NULL") {
        return Some(rest);
    }
    if let Some(hex) = s.strip_prefix("X'") {
        let (body, rest) = hex.split_once('\'')?;
        return (body.len() & 1 == 0 && body.bytes().all(|b| b.is_ascii_hexdigit()))
            .then_some(rest);
    }
    fn digits(s: &str) -> Option<&str> {
        let rest = s.trim_start_matches(|c: char| c.is_ascii_digit());
        (rest.len() < s.len()).then_some(rest)
    }
    let rest = digits(s.strip_prefix('-').unwrap_or(s))?;
    match rest.strip_prefix('.') {
        Some(fraction) => digits(fraction),
        None => Some(rest),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROW: &str = "INSERT INTO `t` (`id`,`v`) VALUES (1,X'002c3b275cff');\n";

    fn run(sql: &str, limit: usize) -> io::Result<String> {
        let mut out = Vec::new();
        let bytes = Batch {
            table: "t",
            limit,
            columns: Columns::default(),
        }
        .copy(sql.as_bytes(), &mut out)?;
        assert_eq!(bytes as usize, sql.len());
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn keeps_order_duplicates_and_distinct_column_lists() {
        let other = "INSERT INTO `t` (`v`,`id`) VALUES (X'',0);\n";
        let data =
            format!("{MODE}{ROW}{ROW}INSERT INTO `t` (`id`,`v`) VALUES (-1.20,NULL);\n{other}");
        assert_eq!(run(&data,1024).unwrap(), format!("{MODE}INSERT INTO `t` (`id`,`v`) VALUES (1,X'002c3b275cff'),(1,X'002c3b275cff'),(-1.20,NULL);\n{other}"));
    }

    #[test]
    fn bounds_rows_bytes_and_single_large_lines() {
        let data = format!("{MODE}{}", ROW.repeat(MAX_ROWS + 1));
        assert_eq!(run(&data, MAX_LINE).unwrap().lines().count(), 3);
        let data = format!("{MODE}{ROW}{ROW}");
        assert_eq!(run(&data, MODE.len()).unwrap(), data);
        let large = ROW.replace("002c3b275cff", &"ab".repeat(MAX_BATCH / 2));
        let data = format!("{MODE}{ROW}{large}{ROW}");
        assert_eq!(run(&data, large.len()).unwrap(), data);
        assert!(run(&data, large.len() - 1).is_err());
    }

    #[test]
    fn rejects_unknown_syntax_and_truncation() {
        for sql in [
            String::new(),
            MODE.into(),
            ROW.into(),
            format!("{MODE}{}", ROW.trim_end()),
            format!("{MODE}{ROW}USE other;\n"),
            format!("{MODE}{}", ROW.replace("`t`", "`other`")),
        ] {
            assert!(run(&sql, 1024).is_err());
        }
        for bad in [
            "1",
            "1,2,3",
            "--1,NULL",
            "1.,NULL",
            "1,X'0'",
            "1,X'gg'",
            "1,'a,b;'",
            "1,now()",
            "1,NULL); DELETE FROM t; SELECT (1,2",
            "1,2),(3,4",
        ] {
            let sql = format!("{MODE}{}", ROW.replace("1,X'002c3b275cff'", bad));
            assert!(run(&sql, 1024).is_err(), "{bad}");
        }
    }
}
