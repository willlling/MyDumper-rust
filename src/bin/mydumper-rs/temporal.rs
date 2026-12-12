//! Validate MySQL text protocol values without converting through a host clock.
pub const UTC: &str = "SET SESSION time_zone='+00:00';";

#[derive(Clone, Copy)]
pub enum Temporal {
    Date,
    DateTime,
    Timestamp,
    Time,
}

impl Temporal {
    pub fn parse(kind: &str) -> Option<Self> {
        Some(match kind {
            "date" => Self::Date,
            "datetime" => Self::DateTime,
            "timestamp" => Self::Timestamp,
            "time" => Self::Time,
            _ => return None,
        })
    }

    // Only the canonical automatic clauses reported by INFORMATION_SCHEMA.
    pub fn metadata(self, default: Option<&str>, extra: &str) -> bool {
        let automatic = matches!(self, Self::Timestamp | Self::DateTime);
        let update = |s: &str| automatic && s.strip_prefix("on update ").is_some_and(current);
        // COLUMN_DEFAULT may retain the original local civil time, even in
        // UTC. Only SHOW CREATE (copied verbatim) renders it in session time.
        let calendar = if automatic { Self::DateTime } else { self };
        match extra {
            "DEFAULT_GENERATED" => automatic && default.is_some_and(current),
            s if s.starts_with("DEFAULT_GENERATED ") => {
                default.is_some_and(current) && update(&s["DEFAULT_GENERATED ".len()..])
            }
            s => (s.is_empty() || update(s)) && default.is_none_or(|v| calendar.valid(v)),
        }
    }

    pub fn valid(self, value: &str) -> bool {
        match self {
            Self::Date => date(value),
            Self::Time => clock(value.strip_prefix('-').unwrap_or(value), true),
            Self::DateTime | Self::Timestamp => {
                let Some((day, time)) = value.split_once(' ') else {
                    return false;
                };
                if !date(day) || !clock(time, false) {
                    return false;
                }
                let seconds = &value[..19];
                !matches!(self, Self::Timestamp)
                    || ("1970-01-01 00:00:01"..="2038-01-19 03:14:07").contains(&seconds)
            }
        }
    }
}

fn current(s: &str) -> bool {
    s == "CURRENT_TIMESTAMP"
        || s.strip_prefix("CURRENT_TIMESTAMP(")
            .is_some_and(|tail| matches!(tail.as_bytes(), [b'0'..=b'6', b')']))
}

fn digits(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

fn date(s: &str) -> bool {
    let mut parts = s.split('-');
    let (Some(y), Some(m), Some(d), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if !digits(y, 4) || !digits(m, 2) || !digits(d, 2) || y < "1000" {
        return false;
    }
    let year = y.parse::<u16>().unwrap();
    let last = match m {
        "02" if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => "29",
        "02" => "28",
        "04" | "06" | "09" | "11" => "30",
        _ if ("01"..="12").contains(&m) => "31",
        _ => return false,
    };
    d >= "01" && d <= last
}

fn clock(s: &str, duration: bool) -> bool {
    let whole = match s.split_once('.') {
        Some((v, f)) if (1..=6).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()) => {
            if duration && v == "838:59:59" && f.bytes().any(|b| b != b'0') {
                return false;
            }
            v
        }
        Some(_) => return false,
        None => s,
    };
    let mut parts = whole.split(':');
    let (Some(h), Some(m), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let hours = if duration {
        digits(h, 2) || (digits(h, 3) && ("100"..="838").contains(&h))
    } else {
        digits(h, 2) && h <= "23"
    };
    hours && digits(m, 2) && m <= "59" && digits(s, 2) && s <= "59"
}

#[cfg(test)]
mod tests {
    use super::Temporal::*;

    #[test]
    fn calendar_and_duration_boundaries() {
        assert!(Date.valid("2000-02-29"));
        for day in [
            "1900-02-29",
            "0000-00-00",
            "2024-00-01",
            "2024-04-31",
            "2024-01-00",
            "0999-12-31",
        ] {
            assert!(!Date.valid(day));
        }
        assert!(DateTime.valid("1969-12-31 23:59:59.999999"));
        assert!(!Timestamp.valid("1970-01-01 00:00:00.999999"));
        assert!(Timestamp.valid("2038-01-19 03:14:07.499999"));
        assert!(!Timestamp.valid("2038-01-19 03:14:08"));
        assert!(Time.valid("-838:59:59"));
        for time in [
            "839:00:00",
            "00:60:00",
            "01:02:03.",
            "00:00:00.0000001",
            "-01:02:03'",
        ] {
            assert!(!Time.valid(time));
        }
        assert!(!DateTime.valid("2024-02-29 24:00:00"));
    }

    #[test]
    fn automatic_clauses_only() {
        for p in 0..=6 {
            let now = format!("CURRENT_TIMESTAMP({p})");
            assert!(Timestamp.metadata(Some(&now), &format!("DEFAULT_GENERATED on update {now}")));
        }
        assert!(DateTime.metadata(None, "on update CURRENT_TIMESTAMP"));
        assert!(!Date.metadata(Some("CURRENT_TIMESTAMP"), "DEFAULT_GENERATED"));
        assert!(!Timestamp.metadata(Some("CURRENT_TIMESTAMP(7)"), "DEFAULT_GENERATED"));
        assert!(!Timestamp.metadata(None, "INVISIBLE"));
        assert!(!DateTime.metadata(Some("(now() + interval 1 day)"), "DEFAULT_GENERATED"));
        assert!(!Date.metadata(Some("0000-00-00"), ""));
    }
}
