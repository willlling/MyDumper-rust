//! Narrow grammar for the native exporter's SHOW CREATE and row format.
use super::{identifier, literal};
use myloader_rs::native::Native;
use myloader_rs::spatial::Spatial;

pub(super) const UTC: &str = "SET SESSION time_zone='+00:00';";
pub(super) const EXPLICIT: &str = "SET SESSION explicit_defaults_for_timestamp=1;";

#[derive(Clone, Copy)]
struct Field<'a> {
    kind: &'a str,
    precision: usize,
}

fn number(s: &str) -> Option<u32> {
    (s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn calendar(s: &str) -> bool {
    if s.len() != 10 || !s.is_ascii() || &s[4..5] != "-" || &s[7..8] != "-" {
        return false;
    }
    let Ok(y) = s[..4].parse::<u32>() else {
        return false;
    };
    let Some(m @ 1..=12) = number(&s[5..7]) else {
        return false;
    };
    let leap = y % 400 == 0 || (y % 4 == 0 && y % 100 != 0);
    let days = [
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
    ];
    y >= 1000 && number(&s[8..]).is_some_and(|d| (1..=days[m as usize - 1]).contains(&d))
}

impl Field<'_> {
    fn accepts(self, token: &str) -> bool {
        if token == "NULL" {
            return true;
        }
        let Some(value) = token.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) else {
            return false;
        };
        if self.kind == "date" {
            return calendar(value);
        }
        let (whole, micros) = value.split_once('.').unwrap_or((value, ""));
        if micros.len() != self.precision
            || !micros.bytes().all(|b| b.is_ascii_digit())
            || value.ends_with('.')
        {
            return false;
        }
        let duration = self.kind == "time";
        let clock = if duration {
            whole.strip_prefix('-').unwrap_or(whole)
        } else {
            let Some((date, time)) = whole.split_once(' ') else {
                return false;
            };
            if !calendar(date)
                || (self.kind == "timestamp"
                    && !("1970-01-01 00:00:01"..="2038-01-19 03:14:07").contains(&whole))
            {
                return false;
            }
            time
        };
        let mut parts = clock.split(':');
        let hour = parts.next().unwrap();
        let valid_hour = number(hour).is_some_and(|n| duration || n < 24)
            || (duration
                && hour.len() == 3
                && ("100"..="838").contains(&hour)
                && hour.bytes().all(|b| b.is_ascii_digit()));
        valid_hour
            && (0..2).all(|_| parts.next().and_then(number).is_some_and(|n| n < 60))
            && parts.next().is_none()
            && !(clock == "838:59:59" && micros.bytes().any(|b| b != b'0'))
            && !(whole == "-00:00:00" && micros.bytes().all(|b| b == b'0'))
    }

    fn defaults(self, tail: &str) -> bool {
        let tail = tail
            .split(" COMMENT ")
            .next()
            .unwrap()
            .trim_end_matches(',');
        let tail = tail.strip_suffix(" INVISIBLE").unwrap_or(tail);
        let tail = tail
            .strip_prefix("NOT NULL")
            .or_else(|| tail.strip_prefix("NULL"))
            .unwrap_or(tail)
            .trim_start();
        let automatic = matches!(self.kind, "timestamp" | "datetime");
        let current = if self.precision == 0 {
            "CURRENT_TIMESTAMP".to_owned()
        } else {
            format!("CURRENT_TIMESTAMP({})", self.precision)
        };
        let (default, update) = tail.split_once("ON UPDATE ").unwrap_or((tail, ""));
        if tail.contains("ON UPDATE ") && (!automatic || update != current) {
            return false;
        }
        match default.trim_end() {
            "" => true,
            clause => clause
                .strip_prefix("DEFAULT ")
                .is_some_and(|v| self.accepts(v) || (automatic && v == current)),
        }
    }
}

enum Column<'a> {
    Temporal(Field<'a>),
    Spatial(Spatial),
    Native(Native),
    Plain { kind: &'a str, required: bool },
}

pub(super) struct Layout<'a> {
    pub prefix: String,
    pub projection: myloader_rs::native::Projection,
    fields: Vec<Column<'a>>,
    pub temporal: bool,
    pub special: bool,
    pub json: Vec<&'a str>,
    pub typed: bool,
    pub writable: String,
}

impl<'a> Layout<'a> {
    pub fn parse(table: &str, ddl: &'a str) -> Option<Self> {
        let layout = myloader_rs::derived::projection(ddl)?;
        let mut fields = Vec::new();
        let mut projection = myloader_rs::native::Projection::default();
        let mut names = Vec::new();
        let mut json = Vec::new();
        for column in ddl.lines().filter_map(|line| line.strip_prefix("  `")) {
            let (name, spec) = column.split_once("` ")?;
            if !identifier(name) {
                return None;
            }
            if layout.computed.contains_key(name) {
                continue;
            }
            names.push(format!("`{name}`"));
            let (ty, tail) = spec.split_once(' ').unwrap_or((spec, ""));
            let ty = ty.trim_end_matches(',');
            let kind = ty.split('(').next()?;
            if Native::recognized(kind) {
                let field = Native::parse(spec)?;
                if field == Native::Json {
                    json.push(name);
                }
                projection.push(name, Some(field));
                fields.push(Column::Native(field));
                continue;
            }
            projection.push(name, None);
            fields.push(
                if matches!(kind, "date" | "datetime" | "time" | "timestamp") {
                    let precision = match ty.strip_prefix(kind)?.as_bytes() {
                        [] => 0,
                        [b'(', n @ b'1'..=b'6', b')'] if kind != "date" => usize::from(n - b'0'),
                        _ => return None,
                    };
                    let field = Field { kind, precision };
                    if !field.defaults(tail) {
                        return None;
                    }
                    Column::Temporal(field)
                } else if Spatial::recognized(ty) {
                    Column::Spatial(Spatial::parse(spec)?)
                } else {
                    Column::Plain {
                        kind,
                        required: tail.split('\'').next()?.contains("NOT NULL"),
                    }
                },
            );
        }
        let temporal = fields.iter().any(|f| matches!(f, Column::Temporal(_)));
        let typed = fields.iter().any(|f| !matches!(f, Column::Plain { .. }));
        Some(Self {
            prefix: format!("INSERT INTO `{table}` ({}) VALUES (", names.join(",")),
            fields,
            projection,
            temporal,
            special: layout.special,
            json,
            typed,
            writable: names.join(","),
        })
    }

    pub fn row(&self, line: &str) -> bool {
        self.validate(line, false)
    }

    // For the restricted SHOW CREATE grammar, also require the exact
    // numeric vs hex token family. NULL must never allocate an implicit ID.
    pub fn canonical_row(&self, line: &str) -> bool {
        self.validate(line, true)
    }

    fn validate(&self, line: &str, canonical: bool) -> bool {
        let Some(values) = line
            .strip_prefix(&self.prefix)
            .and_then(|v| v.strip_suffix(");"))
        else {
            return false;
        };
        let mut tokens = values.split(',');
        self.fields.iter().all(|field| {
            tokens.next().is_some_and(|v| match field {
                Column::Plain { kind, required } if canonical => {
                    if v == "NULL" {
                        return !required;
                    }
                    literal(v)
                        && match *kind {
                            "tinyint" | "smallint" | "mediumint" | "int" | "bigint" => {
                                !v.starts_with('X') && !v.contains('.')
                            }
                            "decimal" => !v.starts_with('X'),
                            _ => v.starts_with('X'),
                        }
                }
                Column::Plain { .. } => literal(v),
                Column::Temporal(time) => time.accepts(v),
                Column::Native(native) => native.accepts(v),
                Column::Spatial(field) => field.accepts(v),
            })
        }) && tokens.next().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restricted_rows_require_explicit_ids_and_matching_literal_types() {
        let ddl = "CREATE TABLE `t` (\n  `id` bigint NOT NULL AUTO_INCREMENT,\n  `v` varbinary(8) DEFAULT NULL\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4";
        let layout = Layout::parse("t", ddl).unwrap();
        let row = |values| {
            layout.canonical_row(&format!("INSERT INTO `t` (`id`,`v`) VALUES ({values});"))
        };
        assert!(row("0,X'00ff'") && row("18446744073709551615,NULL"));
        for bad in [
            "NULL,NULL",
            "1.0,NULL",
            "X'01',NULL",
            "1,2",
            "1,NULL); COMMIT; SELECT (1,2",
        ] {
            assert!(!row(bad));
        }
    }

    #[test]
    fn strict_temporal_tokens() {
        for (kind, precision, good, bad) in [
            ("date", 0, "'2000-02-29'", "'1900-02-29'"),
            ("time", 3, "'-125:00:00.001'", "'838:59:59.001'"),
            (
                "datetime",
                0,
                "'1000-01-01 00:00:00'",
                "'2024-02-01 24:00:00'",
            ),
            (
                "timestamp",
                6,
                "'2038-01-19 03:14:07.000001'",
                "'2038-01-19 03:14:08.000000'",
            ),
        ] {
            let f = Field { kind, precision };
            assert!(f.accepts(good) && f.accepts("NULL"));
            for invalid in [
                bad,
                "0",
                "X'00'",
                "'2024-01-01'); COMMIT; --'",
                "'01:02:03.0000000'",
            ] {
                assert!(!f.accepts(invalid))
            }
        }
    }
}
