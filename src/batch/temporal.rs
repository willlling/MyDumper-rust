//! Recognize typed columns in the exporter's canonical SHOW CREATE output.
//! DDL itself remains trusted and is always sent verbatim.
use super::{invalid, MAX_LINE, MODE, UTC};
use myloader_rs::native::Native;
use std::{
    collections::BTreeMap,
    io::{self, Read},
};

const DEFAULTS: &str = "SET SESSION explicit_defaults_for_timestamp=1;\n";
#[derive(Default)]
pub struct Columns {
    pub writable: Option<String>,
    pub typed: BTreeMap<String, Column>,
}
impl Columns {
    pub fn is_empty(&self) -> bool {
        self.writable.is_none() && self.typed.is_empty()
    }
}

pub enum Column {
    Temporal(Field),
    Native(Native),
}

pub fn needs_utc(columns: &Columns) -> bool {
    columns
        .typed
        .values()
        .any(|f| matches!(f, Column::Temporal(_)))
}

pub struct Field {
    kind: String,
    precision: usize,
}

pub fn schema(reader: impl Read, table: &str) -> io::Result<Columns> {
    let mut text = String::new();
    reader.take(MAX_LINE as u64 + 1).read_to_string(&mut text)?;
    if text.len() > MAX_LINE {
        return Err(invalid());
    }
    let body = text.strip_prefix(MODE).ok_or_else(invalid)?;
    let utc = body.starts_with(UTC);
    let ddl = if utc {
        body.strip_prefix(UTC)
            .and_then(|s| s.strip_prefix(DEFAULTS))
            .ok_or_else(invalid)?
    } else {
        body
    };
    let ddl = ddl
        .strip_prefix(&format!("CREATE TABLE `{table}` (\n"))
        .ok_or_else(invalid)?;
    let layout = myloader_rs::derived::projection(ddl).ok_or_else(invalid)?;
    let mut columns = Columns {
        writable: layout.special.then(|| layout.list()),
        ..Default::default()
    };
    for line in ddl.lines() {
        let Some(def) = line.strip_prefix("  `") else {
            continue;
        };
        let (name, rest) = def.split_once("` ").ok_or_else(invalid)?;
        let rest = rest.trim_end_matches(',');
        let (ty, options) = rest.split_once(' ').unwrap_or((rest, ""));
        let (kind, fsp) = ty.split_once('(').unwrap_or((ty, ""));
        if matches!(kind, "bit" | "year" | "json") {
            let native = Native::parse(ty).ok_or_else(invalid)?;
            let field = Column::Native(native);
            if columns.typed.insert(name.to_owned(), field).is_some() {
                return Err(invalid());
            }
            continue;
        }
        if !matches!(kind, "timestamp" | "datetime" | "time" | "date") {
            continue;
        }
        let precision = match fsp.as_bytes() {
            [] if ty == kind => 0,
            [n @ b'1'..=b'6', b')'] if kind != "date" => usize::from(n - b'0'),
            _ => return Err(invalid()),
        };
        let field = Field {
            kind: kind.to_owned(),
            precision,
        };
        if !field.valid_options(options)
            || columns
                .typed
                .insert(name.to_owned(), Column::Temporal(field))
                .is_some()
        {
            return Err(invalid());
        }
    }
    if utc != needs_utc(&columns) {
        return Err(invalid());
    }
    Ok(columns)
}

impl Field {
    fn valid_options(&self, options: &str) -> bool {
        let options = options.split(" COMMENT ").next().unwrap();
        let options = options.strip_suffix(" INVISIBLE").unwrap_or(options);
        let options = options
            .strip_prefix("NOT NULL")
            .or_else(|| options.strip_prefix("NULL"))
            .unwrap_or(options)
            .trim_start();
        let automatic = matches!(self.kind.as_str(), "timestamp" | "datetime");
        let current = if self.precision == 0 {
            "CURRENT_TIMESTAMP".to_owned()
        } else {
            format!("CURRENT_TIMESTAMP({})", self.precision)
        };
        let (default, update) = options.split_once("ON UPDATE ").unwrap_or((options, ""));
        if options.contains("ON UPDATE ") && (!automatic || update != current) {
            return false;
        }
        match default.trim_end().strip_prefix("DEFAULT ") {
            None => default.is_empty(),
            Some("NULL") => true,
            Some(value) if automatic && value == current => true,
            Some(value) => value
                .strip_prefix('\'')
                .and_then(|v| v.strip_suffix('\''))
                .is_some_and(|v| self.valid(v)),
        }
    }

    pub fn valid(&self, value: &str) -> bool {
        let (v, fraction) = match value.split_once('.') {
            Some((v, f)) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => (v, f),
            Some(_) => return false,
            None => (value, ""),
        };
        if fraction.len() != self.precision {
            return false;
        }
        match self.kind.as_str() {
            "date" => calendar(v),
            "time" => {
                let duration = v.strip_prefix('-').unwrap_or(v);
                clock(duration, 838)
                    && (duration != "838:59:59" || fraction.bytes().all(|b| b == b'0'))
            }
            _ => v.split_once(' ').is_some_and(|(day, hms)| {
                calendar(day)
                    && clock(hms, 23)
                    && (self.kind != "timestamp"
                        || ("1970-01-01 00:00:01"..="2038-01-19 03:14:07").contains(&v))
            }),
        }
    }
}

fn number(s: &str, width: usize) -> Option<u32> {
    if s.len() != width || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn calendar(s: &str) -> bool {
    let mut parts = s.split('-');
    let mut next = |width| number(parts.next()?, width);
    let (Some(y @ 1000..), Some(m @ 1..=12), Some(d @ 1..)) = (next(4), next(2), next(2)) else {
        return false;
    };
    let leap = y % 400 == 0 || (y % 4 == 0 && y % 100 != 0);
    parts.next().is_none()
        && d <= [
            31,
            28 + u32::from(leap),
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ][m as usize - 1]
}

fn clock(s: &str, max: u32) -> bool {
    let mut parts = s.split(':');
    let h = parts.next().unwrap();
    let hours = number(h, 2).or_else(|| number(h, 3).filter(|&n| n >= 100));
    hours.is_some_and(|n| n <= max)
        && (0..2).all(|_| {
            parts
                .next()
                .and_then(|v| number(v, 2))
                .is_some_and(|v| v < 60)
        })
        && parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporal_values_are_bound_to_their_column_and_precision() {
        for (ty, good, bad) in [
            ("date", "2000-02-29", "1900-02-29"),
            ("time(6)", "-838:59:59.000000", "838:59:59.000001"),
            ("time", "36:00:00", "036:00:00"),
            (
                "datetime(1)",
                "1960-01-01 23:59:59.1",
                "1960-01-01 23:59:59.10",
            ),
            ("datetime", "2100-01-01 00:00:00", "2100-01-01 24:00:00"),
            ("timestamp", "2038-01-19 03:14:07", "2038-01-19 03:14:08"),
            ("timestamp", "1970-01-01 00:00:01", "1970-01-01 00:00:00"),
        ] {
            let ddl=format!("{MODE}{UTC}{DEFAULTS}CREATE TABLE `t` (\n  `v` {ty} DEFAULT '{good}'\n) ENGINE=InnoDB;\n");
            assert!(schema(ddl.replace(good, bad).as_bytes(), "t").is_err());
            let fields = schema(ddl.as_bytes(), "t").unwrap();
            let parse = |value: &str| {
                super::super::parse(
                    &format!("INSERT INTO `t` (`v`) VALUES ({value});\n"),
                    "INSERT INTO `t` (",
                    &fields,
                )
                .is_some()
            };
            assert!(parse(&format!("'{good}'")) && parse("NULL"));
            assert!(!parse(&format!("'{bad}'")));
            for wrong in [
                "0",
                "X'00'",
                "CURRENT_TIMESTAMP",
                "'2000-01-01' + 1",
                "'2000-01-01','2000-01-01'",
            ] {
                assert!(!parse(wrong));
            }
        }
    }
}
