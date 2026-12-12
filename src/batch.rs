//! Only the canonical data grammar emitted by mydumper-rs. No general SQL parsing.
use super::Target;
use myloader_rs::identifier;
use std::io::{self, BufRead, BufReader, Read, Write};

const MODE: &str = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';\n";
const MAX_ROWS: usize = 512;
const MAX_BATCH: usize = 512 * 1024;
pub const MAX_LINE: usize = 16 * 1024 * 1024;

pub struct Batch<'a> {
    table: &'a str,
    limit: usize,
}

impl<'a> Batch<'a> {
    pub fn check(target: &Target, db: &str, name: &'a str) -> Result<Self, String> {
        // Plan has validated db.table.chunk and restricted identifiers to ASCII.
        let table = name
            .split('.')
            .nth(1)
            .filter(|t| identifier(t))
            .ok_or("invalid table")?;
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
            limit: packet.min(MAX_LINE) - 256,
        })
    }

    pub fn copy(&self, input: impl Read, mut out: impl Write) -> io::Result<u64> {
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
            if bytes == 0 {
                if line != MODE {
                    return Err(invalid());
                }
                out.write_all(MODE.as_bytes())?;
            } else {
                let (prefix, tuple) = parse(&line, &start).ok_or_else(invalid)?;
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

fn parse<'a>(line: &'a str, start: &str) -> Option<(&'a str, &'a str)> {
    let sql = line.strip_suffix(";\n")?;
    let (columns, tuple) = sql.strip_prefix(start)?.split_once(") VALUES ")?;
    let mut values = tuple.strip_prefix('(')?.strip_suffix(')')?;
    for (i, column) in columns.split(',').enumerate() {
        if !identifier(column.strip_prefix('`')?.strip_suffix('`')?) {
            return None;
        }
        if i > 0 {
            values = values.strip_prefix(',')?;
        }
        values = literal(values)?;
    }
    values
        .is_empty()
        .then(|| (&sql[..sql.len() - tuple.len()], tuple))
}

// Consume one whole token before accepting a separator. Strings are always hex.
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
        let bytes = Batch { table: "t", limit }.copy(sql.as_bytes(), &mut out)?;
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
