//! Native tokens that must be interpreted using the declared MySQL type.
use mysql::{prelude::Queryable, Conn};

mod exact;
pub use exact::{members, Projection};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Native {
    Json,
    Bit(usize),
    Year,
    Float,
    Double,
    Enum(u64),
    Set(u64),
}

impl Native {
    pub fn recognized(kind: &str) -> bool {
        matches!(
            kind,
            "json" | "year" | "bit" | "float" | "double" | "enum" | "set"
        )
    }

    pub fn parse(ty: &str) -> Option<Self> {
        if let Some(args) = ty.strip_prefix("enum(") {
            let n = members(args)?.count;
            return (n <= 65535).then_some(Self::Enum(n as u64));
        }
        if let Some(args) = ty.strip_prefix("set(") {
            let n = members(args)?.count;
            return (n <= 64).then(|| Self::Set(u64::MAX >> (64 - n)));
        }
        match ty.split_ascii_whitespace().next()?.trim_end_matches(',') {
            "float" => Some(Self::Float),
            "double" => Some(Self::Double),
            "json" => Some(Self::Json),
            "year" | "year(4)" => Some(Self::Year),
            other => {
                let width = other
                    .strip_prefix("bit(")?
                    .strip_suffix(')')?
                    .parse()
                    .ok()?;
                (1..=64).contains(&width).then_some(Self::Bit(width))
            }
        }
    }

    pub fn valid(self, bytes: &[u8]) -> bool {
        match self {
            // Borrow the original document. Never deserialize numbers into Rust floats.
            Self::Json => std::str::from_utf8(bytes).is_ok_and(|text| {
                serde_json::from_str::<&serde_json::value::RawValue>(text).is_ok()
            }),
            Self::Float | Self::Double | Self::Enum(_) | Self::Set(_) => {
                std::str::from_utf8(bytes).is_ok_and(|s| self.canonical(s))
            }
            Self::Year => {
                bytes == b"0000"
                    || (bytes.len() == 4
                        && bytes.iter().all(u8::is_ascii_digit)
                        && bytes >= b"1901".as_slice()
                        && bytes <= b"2155".as_slice())
            }
            Self::Bit(width) => {
                (1..=64).contains(&width)
                    && bytes.len() == width.div_ceil(8)
                    && (width % 8 == 0 || bytes[0] >> (width % 8) == 0)
            }
        }
    }

    pub fn accepts(self, token: &str) -> bool {
        if token == "NULL" {
            return true;
        }
        let prefix = match self {
            Self::Float | Self::Double | Self::Enum(_) | Self::Set(_) | Self::Year => {
                return self.valid(token.as_bytes())
            }
            Self::Bit(_) => "X'",
            Self::Json => "_utf8mb4 X'",
        };
        token
            .strip_prefix(prefix)
            .and_then(|v| v.strip_suffix('\''))
            .and_then(|hex| hex::decode(hex).ok())
            .is_some_and(|b| self.valid(&b))
    }
}

// SQL equality alone considers e.g. JSON DECIMAL 1.0 and DOUBLE 1.0 equal.
// Walk the original binary document on the server, including object members
// (JSON_KEYS provides JSON-quoted path legs). Check the same UTF-8 reparse
// used by INSERT. A changed target with identical wire text must also fail.
pub fn check_json(c: &mut Conn, db: &str, table: &str, name: &str) -> Result<(), String> {
    let query = format!(
        r#"WITH RECURSIVE nodes(v) AS (
        SELECT `{name}` FROM `{db}`.`{table}` WHERE `{name}` IS NOT NULL
        UNION ALL
        SELECT JSON_EXTRACT(v, IF(JSON_TYPE(v)='ARRAY', CONCAT('$[',n-1,']'),
            CONCAT('$.',JSON_EXTRACT(JSON_KEYS(v),CONCAT('$[',n-1,']')))))
        FROM nodes JOIN JSON_TABLE(
            IF(JSON_TYPE(v)='ARRAY',v,COALESCE(JSON_KEYS(v),JSON_ARRAY())),
            '$[*]' COLUMNS(n FOR ORDINALITY)) AS ords
    ), checked AS (
        SELECT v, CAST(CAST(v AS CHAR CHARACTER SET utf8mb4) AS JSON) AS parsed FROM nodes
    )
    SELECT 1 FROM checked WHERE v IS NULL OR NOT (v <=> parsed)
        OR NOT (JSON_TYPE(v) <=> JSON_TYPE(parsed))
        OR NOT (CAST(v AS BINARY) <=> CAST(parsed AS BINARY)) LIMIT 1"#
    );
    match c.query_first::<u8, _>(query) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(format!(
            "JSON value or type cannot round-trip: {table}.{name}"
        )),
        Err(_) => Err(format!("JSON round-trip check failed: {table}.{name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::Native::*;

    #[test]
    fn exact_bit_width_and_unused_bits() {
        for width in 1_usize..=64 {
            let mut high = vec![0; width.div_ceil(8)];
            high[0] = 1 << ((width - 1) % 8);
            assert!(Bit(width).valid(&high));
            assert!(!Bit(width).valid(&high[1..]));
            if width % 8 != 0 {
                high[0] <<= 1;
                assert!(!Bit(width).valid(&high));
            }
        }
        assert!(Bit(9).accepts("X'0001'"));
        assert!(!Bit(9).accepts("X'01'"));
        assert!(!Bit(64).accepts("18446744073709551615"));
        assert!(super::Native::parse("bit(65)").is_none());
        assert!(super::Native::parse("bit(0)").is_none());
    }

    #[test]
    fn year_never_uses_mysql_short_year_conversion() {
        for year in ["NULL", "0000", "1901", "2155"] {
            assert!(Year.accepts(year));
        }
        for year in ["0", "'0'", "'0000'", "69", "1900", "2156", "2e03"] {
            assert!(!Year.accepts(year));
        }
    }

    #[test]
    fn json_requires_a_single_utf8_document() {
        assert!(Json.accepts("NULL"));
        assert!(Json.accepts("_utf8mb4 X'6e756c6c'"));
        assert!(Json.valid(b"[18446744073709551615,1.0,1e100]"));
        for token in [
            "X'6e756c6c'",
            "_utf8mb4 X'ff'",
            "_utf8mb4 X'7b'",
            "_utf8mb4 X'5b5d5b5d'",
            "_utf8mb4 X'31' + 1",
            "1",
        ] {
            assert!(!Json.accepts(token));
        }
    }
}
