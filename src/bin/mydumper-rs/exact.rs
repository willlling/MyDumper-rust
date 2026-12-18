use super::{source, Conn, Native, Queryable, Result, Value};
use myloader_rs::native::members;

// SHOW CREATE can round FLOAT defaults or print different SET masks as ''.
// Read the actual default even on empty tables. Replace only the quoted value.
pub(super) fn default_value(
    c: &mut Conn,
    db: &str,
    table: &str,
    name: &str,
    ty: Native,
    ddl: &mut String,
) -> Result<()> {
    let marker = format!("\n  `{name}` ");
    let (_, definition) = ddl.split_once(&marker).ok_or("missing exact column")?;
    let spec = definition.lines().next().ok_or("missing column type")?;
    if Native::parse(spec) != Some(ty) {
        return Err("inconsistent native column definition".into());
    }
    let (tail, empty_bit) = match ty {
        Native::Set(_) | Native::Enum(_) => {
            let args = spec.split_once('(').ok_or("missing members")?.1;
            let list = members(args).ok_or("invalid members")?;
            // MySQL can substitute '?' for a supplementary character even in
            // utf8mb4 SHOW CREATE and COLUMN_TYPE. This includes unused labels.
            if args[..args.len() - list.tail.len()].contains('?') {
                return Err("ambiguous member character in SHOW CREATE".into());
            }
            match (ty, list.empty) {
                (Native::Set(_), Some(i)) => (list.tail, Some(1u64 << i)),
                _ => return Ok(()),
            }
        }
        _ => (spec, None),
    };
    let Some((before, value)) = tail.split_once(" DEFAULT '") else {
        return Ok(());
    };
    if before.contains(" COMMENT ") {
        return Ok(());
    }
    let expr = ty.expression(&format!("DEFAULT(`{name}`)"));
    let x: Value = source(c.exec_first(
        format!("SELECT {expr} FROM (SELECT 1) AS seed LEFT JOIN `{db}`.`{table}` ON FALSE"),
        (),
    ))?
    .ok_or("missing native default")?;
    let token = ty
        .token(&x)
        .filter(|s| ty.accepts(s))
        .ok_or("non-reversible native default")?;
    // Preserve ordinary quoted SET defaults. Numeric defaults can undergo
    // different validation at CREATE time even when INSERT accepts them.
    if let Some(bit) = empty_bit {
        if token.parse::<u64>()? & bit == 0 {
            return Ok(());
        }
    }
    let start =
        ddl.len() - definition.len() + (spec.len() - tail.len()) + before.len() + " DEFAULT ".len();
    let len = literal_len(value).ok_or("invalid native default")?;
    ddl.replace_range(start..start + len, &token);
    Ok(())
}

// Input starts just after the opening quote. Leave any versioned INVISIBLE
// directive, comment or trailing comma outside the replacement range.
fn literal_len(value: &str) -> Option<usize> {
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next()?;
            }
            '\'' if chars.as_str().starts_with('\'') => {
                chars.next()?;
            }
            '\'' => return Some(1 + value.len() - chars.as_str().len()),
            _ => {}
        }
    }
    None
}

#[test]
fn replace_only_the_quoted_default() {
    for literal in ["'1'", "''", "'茶''s'", r"'a\\b'", "'a COMMENT b'"] {
        let mut def = format!("float DEFAULT {literal} /*!80023 INVISIBLE */ COMMENT 'a',");
        let start = "float DEFAULT ".len();
        let len = literal_len(&def[start + 1..]).unwrap();
        def.replace_range(start..start + len, "1.0000001192092896e0");
        assert_eq!(
            def,
            "float DEFAULT 1.0000001192092896e0 /*!80023 INVISIBLE */ COMMENT 'a',"
        );
    }
    assert_eq!(literal_len("unterminated"), None);
}
