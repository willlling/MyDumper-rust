//! Writable projection for canonical MySQL 8 SHOW CREATE output.
//! Restrict computation to exact arithmetic. In particular, even an integer
//! result can depend on time_zone, PAD_CHAR_TO_FULL_LENGTH or division scale.
use crate::identifier;
use std::collections::BTreeMap;

pub const MARKER: &str = "/*!80023 INVISIBLE */";

pub struct Projection<'a> {
    pub writable: Vec<&'a str>,
    pub computed: BTreeMap<&'a str, &'a str>,
    pub special: bool,
}

impl Projection<'_> {
    pub fn list(&self) -> String {
        format!("`{}`", self.writable.join("`,`"))
    }
}

fn exact(ty: &str) -> bool {
    matches!(
        ty.split('(').next(),
        Some("tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "decimal")
    )
}

// MySQL prints binary operations fully parenthesized. The complete grammar
// excludes coercions, functions, unquoted names, division and SQL fragments.
fn expression<'a>(s: &'a str, inputs: &BTreeMap<&str, bool>, depth: usize) -> Option<&'a str> {
    if depth > 64 {
        return None;
    }
    if let Some(rest) = s.strip_prefix('(') {
        let left = expression(rest, inputs, depth + 1)?;
        let right = left
            .strip_prefix(" + ")
            .or_else(|| left.strip_prefix(" - "))
            .or_else(|| left.strip_prefix(" * "))?;
        return expression(right, inputs, depth + 1)?.strip_prefix(')');
    }
    if let Some(rest) = s.strip_prefix('`') {
        let (name, tail) = rest.split_once('`')?;
        return inputs.get(name).copied()?.then_some(tail);
    }
    let tail = s.trim_start_matches(|c: char| c.is_ascii_digit());
    (s.len() != tail.len() && s[..s.len() - tail.len()].parse::<i64>().is_ok()).then_some(tail)
}

pub fn projection(ddl: &str) -> Option<Projection<'_>> {
    let mut inputs = BTreeMap::new();
    let mut writable = Vec::new();
    let mut computed = BTreeMap::new();
    let mut special = false;
    for line in ddl.lines().filter_map(|l| l.strip_prefix("  `")) {
        let (name, spec) = line.trim_end_matches(',').split_once("` ")?;
        let (ty, options) = spec.split_once(' ').unwrap_or((spec, ""));
        let signed =
            exact(ty) && !options.starts_with("unsigned") && !options.starts_with("zerofill");
        if !identifier(name) || inputs.insert(name, signed).is_some() {
            return None;
        }
        special |= options.contains("INVISIBLE");
        let options = options.strip_prefix("unsigned ").unwrap_or(options);
        if let Some(body) = options.strip_prefix("GENERATED ALWAYS AS (") {
            if !exact(ty) {
                return None;
            }
            let (expr, _) = body
                .rsplit_once(") STORED")
                .or_else(|| body.rsplit_once(") VIRTUAL"))?;
            computed.insert(name, expr);
            special = true;
        } else {
            writable.push(name);
        }
    }
    for expr in computed.values() {
        if !expression(expr, &inputs, 0)?.is_empty() {
            return None;
        }
    }
    if special && writable.is_empty() {
        return None;
    }
    Some(Projection {
        writable,
        computed,
        special,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordered_projection_and_dependencies() {
        let ddl = "  `x` int GENERATED ALWAYS AS ((`a` + 2)) STORED,\n  `a` int DEFAULT '3' INVISIBLE,\n  `y` bigint GENERATED ALWAYS AS ((`x` * `a`)) VIRTUAL,\n  `b` text COMMENT 'GENERATED ALWAYS AS (x) STORED'";
        assert_eq!(projection(ddl).unwrap().list(), "`a`,`b`");
        for bad in ["`b`", "`missing`", "hour(`a`)", "(`a` / 2)", "1; SELECT 1"] {
            assert!(projection(&ddl.replace("(`a` + 2)", bad)).is_none());
        }
        assert!(projection(&ddl.replace("int DEFAULT", "int unsigned DEFAULT")).is_none());
    }
}
