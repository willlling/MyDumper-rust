//! Keep metadata in UTF-8. Only row results need the original column bytes.
use super::{source, Conn, Queryable, Result};

fn supported(name: &str) -> bool {
    matches!(name, "utf8mb4" | "utf8mb3" | "latin1" | "gbk")
}

// MySQL accepts structurally valid but unmapped GBK pairs. Even strict
// CONVERT can silently substitute '?'. Compare bytes, never collation weights.
fn reversible(expr: &str, charset: &str) -> String {
    format!("(CAST({expr} AS BINARY) <=> CAST(CONVERT(CONVERT({expr} USING utf8mb4) USING {charset}) AS BINARY))")
}

#[derive(Default)]
pub(super) struct Checks {
    rows: Vec<String>,
}

impl Checks {
    pub(super) fn add(&mut self, column: &str, charset: &str) -> Result<()> {
        if !supported(charset) {
            return Err("unsupported text character set".into());
        }
        if matches!(charset, "gbk" | "latin1") {
            self.rows.push(reversible(&format!("`{column}`"), charset));
        }
        Ok(())
    }

    pub(super) fn projection(self, c: &mut Conn, db: &str, table: &str) -> Result<String> {
        if self.rows.is_empty() {
            return Ok(String::new());
        }
        let fields: Vec<(String, String)> = source(c.exec(
            "SELECT column_name,character_set_name FROM information_schema.columns
             WHERE BINARY table_schema=? AND BINARY table_name=?
             AND character_set_name IN ('latin1','gbk') AND column_default IS NOT NULL",
            (db, table),
        ))?;
        let mut defaults = Vec::new();
        for (name, charset) in fields {
            if !super::identifier(&name) || !matches!(charset.as_str(), "gbk" | "latin1") {
                return Err("unexpected text default metadata".into());
            }
            defaults.push(reversible(&format!("DEFAULT(`{name}`)"), &charset));
        }
        if !defaults.is_empty() {
            // INFORMATION_SCHEMA already converts defaults to Unicode. Ask
            // for DEFAULT(column) directly, even on a completely empty table.
            let checks = defaults.join(" AND ");
            let ok: Option<u8> = source(c.query_first(format!(
                "SELECT {checks} FROM (SELECT 1) AS seed LEFT JOIN `{db}`.`{table}` ON FALSE"
            )))?;
            if ok != Some(1) {
                return Err(format!("lossy text default in {table}").into());
            }
        }
        Ok(format!(",{}", self.rows.join(" AND ")))
    }
}

// Check inherited defaults even on empty databases and numeric-only tables.
pub(super) fn catalog(c: &mut Conn, db: &str) -> Result<()> {
    let names: Vec<String> = source(c.exec(
        "SELECT default_character_set_name FROM information_schema.schemata
         WHERE BINARY schema_name=?
         UNION
         SELECT character_set_name FROM information_schema.tables t
         JOIN information_schema.collations co ON co.collation_name=t.table_collation
         WHERE BINARY t.table_schema=?",
        (db, db),
    ))?;
    if names.is_empty() || !names.iter().all(|name| supported(name)) {
        return Err("unsupported text character set in database or table default".into());
    }
    Ok(())
}
