//! Canonical SQL for values that MySQL's text protocol may render ambiguously.
use super::Native;
use mysql::{prelude::Queryable, Conn, Row, Value};

pub struct Members<'a> {
    pub count: usize,
    pub empty: Option<usize>,
    pub tail: &'a str,
}

// SHOW CREATE quotes labels and doubles quotes. A comma or parenthesis
// inside a label must never change the bounds of an ordinal or bitmap.
pub fn members(mut s: &str) -> Option<Members<'_>> {
    let mut count = 0;
    let mut empty = None;
    loop {
        let mut chars = s.strip_prefix('\'')?.chars();
        loop {
            match chars.next()? {
                '\\' => {
                    chars.next()?;
                }
                '\'' if chars.as_str().starts_with('\'') => {
                    chars.next()?;
                }
                '\'' => break,
                _ => {}
            }
        }
        if s.len() - chars.as_str().len() == 2 {
            empty = Some(count);
        }
        count += 1;
        s = chars.as_str();
        if let Some(rest) = s.strip_prefix(')') {
            return Some(Members {
                count,
                empty,
                tail: rest,
            });
        }
        s = s.strip_prefix(',')?;
    }
}

impl Native {
    pub fn exact(self) -> bool {
        matches!(
            self,
            Self::Float | Self::Double | Self::Enum(_) | Self::Set(_)
        )
    }

    pub fn expression(self, name: &str) -> String {
        match self {
            Self::Enum(_) | Self::Set(_) => format!("CAST({name} AS UNSIGNED)"),
            _ => name.to_owned(),
        }
    }

    pub fn token(self, value: &Value) -> Option<String> {
        match (self, value) {
            // Promote exactly before printing. A shortest f32 decimal can be
            // above FLT_MAX when MySQL first parses the literal as a double.
            (Self::Float, Value::Float(x)) => real(f64::from(*x)),
            (Self::Double, Value::Double(x)) => real(*x),
            (Self::Enum(_) | Self::Set(_), Value::UInt(n)) => Some(n.to_string()),
            (Self::Enum(_) | Self::Set(_), Value::Int(n)) if *n >= 0 => Some(n.to_string()),
            _ => None,
        }
    }

    pub(super) fn canonical(self, s: &str) -> bool {
        match self {
            Self::Float | Self::Double => {
                let Ok(x) = s.parse::<f64>() else {
                    return false;
                };
                (self != Self::Float || f64::from(x as f32) == x) && real(x).as_deref() == Some(s)
            }
            Self::Enum(max) | Self::Set(max) => s.parse::<u64>().is_ok_and(|n| {
                n <= max && (n != 0 || matches!(self, Self::Set(_))) && n.to_string() == s
            }),
            _ => false,
        }
    }
}

fn real(x: f64) -> Option<String> {
    (x.is_finite() && x.to_bits() != (-0.0f64).to_bits()).then(|| format!("{x:e}"))
}

#[derive(Default)]
pub struct Projection {
    fields: Vec<(String, Option<Native>)>,
    binary: bool,
}

impl Projection {
    pub fn push(&mut self, name: &str, ty: Option<Native>) {
        let exact = ty.filter(|t| t.exact());
        self.binary |= exact.is_some();
        self.fields.push((format!("`{name}`"), exact));
    }

    pub fn rows<'a>(
        &self,
        c: &'a mut Conn,
        check: &str,
        from: &str,
    ) -> mysql::Result<Box<dyn Iterator<Item = mysql::Result<Row>> + 'a>> {
        let list = self
            .fields
            .iter()
            .map(|(name, ty)| match ty {
                Some(t) => t.expression(name),
                // Keep the existing protocol spelling of temporal, YEAR, DECIMAL,
                // JSON, etc., and the stored bytes of mixed-charset columns.
                None if self.binary => format!("CAST({name} AS BINARY)"),
                None => name.clone(),
            })
            .collect::<Vec<_>>()
            .join(",");
        let query = format!("SELECT {list}{check} FROM {from}");
        if self.binary {
            Ok(Box::new(c.exec_iter(query, ())?))
        } else {
            Ok(Box::new(c.query_iter(query)?))
        }
    }

    pub fn kind(&self, i: usize) -> Option<Native> {
        self.fields[i].1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Native::*;

    #[test]
    fn finite_scientific_tokens_round_trip_including_subnormal_values() {
        for x in [
            0.,
            1.,
            f32::MAX,
            -f32::MAX,
            f32::MIN_POSITIVE,
            f32::from_bits(1),
            f32::from_bits(0x3f800001),
        ] {
            let token = Float.token(&Value::Float(x)).unwrap();
            assert!(Float.accepts(&token));
            assert_eq!(
                token.parse::<f64>().unwrap().to_bits(),
                f64::from(x).to_bits()
            );
        }
        for x in [
            0.,
            -1.,
            f64::MAX,
            -f64::MAX,
            f64::MIN_POSITIVE,
            f64::from_bits(1),
            1. + f64::EPSILON,
        ] {
            let token = Double.token(&Value::Double(x)).unwrap();
            assert!(Double.accepts(&token));
            assert_eq!(token.parse::<f64>().unwrap().to_bits(), x.to_bits());
        }
        for x in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.0] {
            assert!(Double.token(&Value::Double(x)).is_none());
        }
        for token in [
            "-0e0", "1", "1e999", "1e-999", "NaN", "inf", "1e0+1", "1e0;", "'1e0'",
        ] {
            assert!(!Double.accepts(token) && !Float.accepts(token));
        }
        assert!(!Float.accepts("1.0000000000000002e0"));
        assert!(Native::parse("double(12,5)").is_none());
        assert_eq!(Native::parse("float unsigned DEFAULT NULL"), Some(Float));
    }

    #[test]
    fn member_bounds_and_quoting() {
        let spec = r"enum('2','1','','a b','a,b','it''s','\\',')') DEFAULT '1'";
        assert_eq!(Native::parse(spec), Some(Enum(8)));
        assert_eq!(Native::parse("set('','x','y')"), Some(Set(7)));
        for s in ["0", "'1'", "''", "01", "-1", "9", "1e0"] {
            assert!(!Enum(8).accepts(s));
        }
        assert!(Enum(8).accepts("3") && Enum(8).accepts("NULL"));
        assert!(Set(7).accepts("0") && Set(7).accepts("7") && !Set(7).accepts("8"));
        let labels = (0..64)
            .map(|i| format!("'{i}'"))
            .collect::<Vec<_>>()
            .join(",");
        let full = Native::parse(&format!("set({labels})")).unwrap();
        assert!(full.accepts("18446744073709551615"));
        assert!(!full.accepts("18446744073709551616"));
        assert!(Native::parse(&format!("set({labels},'x')")).is_none());
        assert!(Native::parse("enum('x','unfinished)").is_none());
    }
}
