//! Recognize entire SHOW CREATE strings, including whitespace. SQL sent to
//! MySQL is rebuilt from bounded atoms, never split on a delimiter.
use super::{Archive, Result};
use std::collections::BTreeSet;

const DEFAULT: &str = "ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION";
pub const COLLATION: &str = "utf8mb4_0900_ai_ci";
const INVALID: &str = "unsupported stored program definition or missing dependency";

pub fn name(s: &str) -> bool {
    myloader_rs::identifier(s)
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes().all(|c| !c.is_ascii_uppercase())
}

pub fn table(t: &str) -> String {
    format!("CREATE TABLE `{t}` (\n  `id` int NOT NULL,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE={COLLATION}")
}

fn date(s: &str) -> bool {
    let parts = s
        .split(['-', ' ', ':'])
        .map(str::parse::<u32>)
        .collect::<std::result::Result<Vec<_>, _>>();
    let Ok(parts) = parts else { return false };
    let &[y, m, d, h, i, ss] = parts.as_slice() else {
        return false;
    };
    let days = match m {
        2 => 28 + u32::from(y.is_multiple_of(4)),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return false,
    };
    (2001..=2037).contains(&y)
        && (1..=days).contains(&d)
        && h < 24
        && i < 60
        && ss < 60
        && s == format!("{y}-{m:02}-{d:02} {h:02}:{i:02}:{ss:02}")
}

fn number(s: &str) -> Result<i32> {
    s.parse::<i32>()
        .ok()
        .filter(|n| n.to_string() == s)
        .ok_or(INVALID.into())
}

impl Archive {
    pub fn statements(&self) -> Result<Vec<(&str, String)>> {
        let (user, host) = self.owner.split_once('@').ok_or(INVALID)?;
        if !name(user)
            || !matches!(host, "localhost" | "%" | "127.0.0.1")
            || !name(&self.db)
            || !myloader_rs::database(&self.db)
            || self.objects.is_empty()
            || self.objects.len() > 256
            || self.tables.len() > 64
            || self.tables.iter().any(|(t, ids)| {
                !name(t) || ids.len() > 10000 || ids.windows(2).any(|p| p[0] >= p[1])
            })
        {
            return Err("invalid programs-v1 scope, identity or table data".into());
        }
        let mut functions = BTreeSet::new();
        let mut result = Vec::new();
        let mut last = None;
        let db = &self.db;
        for (kind, n, mode, sql) in &self.objects {
            let key = (kind, n);
            if !name(n)
                || last.is_some_and(|prev| prev >= key)
                || !matches!(
                    mode.as_str(),
                    DEFAULT | "STRICT_ALL_TABLES" | "STRICT_TRANS_TABLES"
                )
            {
                return Err("invalid program order, name or SQL mode".into());
            }
            last = Some(key);
            let prefix = format!("CREATE DEFINER=`{user}`@`{host}`");
            let ddl = match kind.as_str() {
                "1F" => {
                    functions.insert(n.as_str());
                    let op = sql.rsplit_once("RETURN p ").ok_or(INVALID)?.1;
                    let (symbol, value) = op.split_once(' ').ok_or(INVALID)?;
                    if !matches!(symbol, "+" | "-" | "*") {
                        return Err(INVALID.into());
                    }
                    let value = number(value)?;
                    format!("{prefix} FUNCTION `{n}`(p INT) RETURNS int\n    NO SQL\n    DETERMINISTIC\n    SQL SECURITY INVOKER\nRETURN p {symbol} {value}")
                }
                "2P" => {
                    let expr = sql.rsplit_once("SELECT ").ok_or(INVALID)?.1;
                    let (f, tail) = expr
                        .strip_prefix(&format!("{db}."))
                        .and_then(|s| s.split_once("(p)"))
                        .ok_or(INVALID)?;
                    if !functions.contains(f) {
                        return Err(INVALID.into());
                    }
                    let from = if tail.is_empty() {
                        String::new()
                    } else {
                        let t = tail
                            .strip_prefix(" FROM `")
                            .and_then(|s| s.strip_suffix("` WHERE id = p"))
                            .ok_or(INVALID)?;
                        if !self.tables.contains_key(t) {
                            return Err(INVALID.into());
                        }
                        format!(" FROM `{t}` WHERE id = p")
                    };
                    format!("{prefix} PROCEDURE `{n}`(IN p INT)\n    READS SQL DATA\n    SQL SECURITY INVOKER\nSELECT {db}.{f}(p){from}")
                }
                "3E" => {
                    let (start, call) = sql
                        .split_once(" STARTS '")
                        .and_then(|(_, s)| s.split_once("' ON COMPLETION PRESERVE DISABLE DO DO "))
                        .ok_or(INVALID)?;
                    let (f, arg) = call
                        .strip_prefix(&format!("{db}."))
                        .and_then(|s| s.strip_suffix(')'))
                        .and_then(|s| s.split_once('('))
                        .ok_or(INVALID)?;
                    if !date(start) || !functions.contains(f) {
                        return Err(INVALID.into());
                    }
                    let arg = number(arg)?;
                    format!("{prefix} EVENT `{n}` ON SCHEDULE EVERY 1 DAY STARTS '{start}' ON COMPLETION PRESERVE DISABLE DO DO {db}.{f}({arg})")
                }
                _ => return Err(INVALID.into()),
            };
            if ddl != *sql {
                return Err(INVALID.into());
            }
            result.push((mode.as_str(), ddl));
        }
        Ok(result)
    }
}

#[test]
fn calendar() {
    assert!(date("2024-02-29 23:59:59"));
    for s in [
        "2025-02-29 00:00:00",
        "2038-01-01 00:00:00",
        "2025-04-31 12:00:00",
        "2025-01-01 00:00:00'",
    ] {
        assert!(!date(s))
    }
}

#[test]
fn only_canonical_single_statements() {
    let mut archive=Archive{
        db:"demo".into(), owner:"owner@localhost".into(), tables:Default::default(),
        objects: vec![("1F".into(),"fn_scale".into(),DEFAULT.into(),
            "CREATE DEFINER=`owner`@`localhost` FUNCTION `fn_scale`(p INT) RETURNS int\n    NO SQL\n    DETERMINISTIC\n    SQL SECURITY INVOKER\nRETURN p * 3".into())],
    };
    let canonical = archive.objects[0].3.clone();
    assert_eq!(archive.statements().unwrap()[0].1, canonical);
    for (from, to) in [
        ("INVOKER", "DEFINER"),
        ("owner", "admin"),
        ("p INT", "p INT, q INT"),
        (" * 3", " * 3; DO 1"),
        (" * 3", " * 3\nDELIMITER //"),
        (" * 3", " * 3 /*!80000 + 1 */"),
        (" * 3", " * 3\0"),
        (" * 3", " * 2147483648"),
        (" * 3", " * other.fn(p)"),
    ] {
        archive.objects[0].3 = canonical.replace(from, to);
        assert!(archive.statements().is_err(), "{to:?}");
    }
    archive.objects[0].3 = canonical;
    archive.objects.push(archive.objects[0].clone());
    assert!(archive.statements().is_err());
}
