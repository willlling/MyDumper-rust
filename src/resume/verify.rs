//! Compare the committed prefix with one scan per table.
//! Both multisets must be fixed before the fresh verification salt is drawn.
use super::{sql, Backup, Layout, Result};
use mysql::{prelude::Queryable, Conn, Value};
use sha2::{Digest, Sha256};

#[derive(Default, PartialEq, Eq)]
pub(super) struct Bag {
    count: u64,
    sum: [u8; 32],
}

impl Bag {
    pub(super) fn add(&mut self, row: Sha256) -> Result<()> {
        self.count = self.count.checked_add(1).ok_or("row count overflow")?;
        // Little-endian addition modulo 2^256. Equal rows add repeatedly.
        let mut carry = 0u16;
        for (byte, term) in self.sum.iter_mut().zip(row.finalize()) {
            let total = *byte as u16 + term as u16 + carry;
            *byte = total as u8;
            carry = total >> 8;
        }
        Ok(())
    }
}

pub(super) fn field(row: &mut Sha256, value: Option<&[u8]>) {
    match value {
        None => row.update([0]),
        Some(bytes) => {
            row.update([1]);
            row.update((bytes.len() as u64).to_be_bytes());
            row.update(bytes);
        }
    }
}

pub(super) fn native_row(seed: &Sha256, line: &str, prefix: &str) -> Result<Sha256> {
    // Preflight has checked the grammar and the reader rechecks the stored hash.
    let values = line
        .strip_prefix(prefix)
        .and_then(|s| s.strip_suffix(");"))
        .ok_or("invalid committed INSERT or column order")?;
    let mut row = seed.clone();
    for value in values.split(',') {
        if value == "NULL" {
            field(&mut row, None);
        } else if let Some(hex) = value
            .strip_prefix("_utf8mb4 ")
            .unwrap_or(value)
            .strip_prefix("X'")
            .and_then(|v| v.strip_suffix('\''))
        {
            let bytes = hex::decode(hex).map_err(|_| "invalid committed hex literal")?;
            field(&mut row, Some(&bytes));
        } else if let Some(time) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
            // Only temporal tokens use quotes. Both sessions read in UTC.
            // Preserve fractional digits and signed, possibly three-digit hours.
            field(&mut row, Some(time.as_bytes()));
        } else {
            // The exporter writes exact integer and DECIMAL text without conversion.
            field(&mut row, Some(value.as_bytes()));
        }
    }
    Ok(row)
}

pub(super) fn table(
    c: &mut Conn,
    backup: &Backup,
    table: &str,
    schema: &str,
    chunks: &[(usize, u64)],
) -> Result<()> {
    if chunks.is_empty() {
        let exists = sql(c.query_first::<u8, _>(format!(
            "SELECT EXISTS(SELECT 1 FROM `{}`.`{table}`)",
            backup.db
        )))?;
        return if exists == Some(0) {
            Ok(())
        } else {
            Err(format!("target row count mismatch: {table}"))
        };
    }
    let ddl = backup.schema(schema)?;
    let layout = Layout::parse(table, &ddl).ok_or("invalid committed schema")?;
    for name in &layout.json {
        myloader_rs::native::check_json(c, backup.db, table, name)?;
    }
    let source = format!("`{}`.`{table}`", backup.db);
    let salt: Vec<u8> =
        sql(c.query_first("SELECT RANDOM_BYTES(32)"))?.ok_or("missing verification salt")?;
    let from = source;
    let source = format!("{from} LIMIT 0");
    let seed = Sha256::new_with_prefix(salt);
    // SELECT * would omit invisible inputs and include derived values. Check the
    // complete ordered column list against every INSERT, even for keyless rows.
    // Compare stored bytes, including non-UTF-8 text, against native hex.
    sql(c.query_drop("SET character_set_results=binary"))?;
    let rows = sql(c.query_iter(format!("SELECT {} FROM {source}", layout.writable)))?;
    let columns = rows
        .columns()
        .as_ref()
        .iter()
        .map(|col| col.name_str().into_owned())
        .collect::<Vec<_>>()
        .join("`,`");
    drop(rows);
    if layout.prefix != format!("INSERT INTO `{table}` (`{columns}`) VALUES (") {
        return Err("invalid committed INSERT or column order".into());
    }
    let rows = sql(layout.projection.rows(c, "", &from))?;
    let mut actual = Bag::default();
    for result in rows {
        let mut row = seed.clone();
        for (i, value) in sql(result)?.unwrap().into_iter().enumerate() {
            match value {
                Value::NULL => field(&mut row, None),
                Value::Bytes(bytes) => field(&mut row, Some(&bytes)),
                other => {
                    let token = layout
                        .projection
                        .kind(i)
                        .and_then(|ty| ty.token(&other))
                        .ok_or("unexpected target value")?;
                    field(&mut row, Some(token.as_bytes()));
                }
            }
        }
        actual.add(row)?;
    }

    sql(c.query_drop("SET character_set_results=utf8mb4"))?;
    let mut expected = Bag::default();
    for &(index, n) in chunks {
        let name = backup.chunks[index];
        let count = backup.rows(index, &layout, |line| {
            expected.add(native_row(&seed, line, &layout.prefix)?)
        })?;
        if count != n {
            return Err(format!("ledger row count mismatch: {name}"));
        }
    }
    if actual.count != expected.count {
        return Err(format!("target row count mismatch: {table}"));
    }
    if actual.sum != expected.sum {
        return Err(format!("target row content mismatch: {table}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bag(rows: &[&str]) -> Bag {
        let mut result = Bag::default();
        for values in rows {
            let sql = format!("INSERT INTO `t` (`a`,`b`) VALUES ({values});");
            result
                .add(
                    native_row(&Sha256::new(), &sql, "INSERT INTO `t` (`a`,`b`) VALUES (").unwrap(),
                )
                .unwrap();
        }
        result
    }

    #[test]
    fn unordered_with_multiplicity() {
        let a = "NULL,X''";
        let b = "X'',NULL";
        assert!(bag(&[a, b, a]) == bag(&[a, a, b]));
        assert!(bag(&[a, a, b, b]) != bag(&[b, b, b, b]));
        assert!(bag(&[a]) != bag(&["X'',X''"]));
        assert!(bag(&["X'61',X'6263'"]) != bag(&["X'6162',X'63'"]));
        assert!(bag(&["1,23"]) != bag(&["12,3"]));
    }

    #[test]
    fn temporal_text_matches_wire_bytes() {
        let mut wire = Sha256::new();
        field(&mut wire, Some(b"-125:00:00.000001"));
        field(&mut wire, Some(b"2024-02-29 00:00:00.100"));
        let mut rows = Bag::default();
        rows.add(wire).unwrap();
        assert!(rows == bag(&["'-125:00:00.000001','2024-02-29 00:00:00.100'"]));
        assert!(rows != bag(&["'-125:00:00.000002','2024-02-29 00:00:00.100'"]));
    }

    #[test]
    fn require_all_columns_in_order() {
        for names in ["a", "b`,`a", "a`,`a"] {
            let sql = format!("INSERT INTO `t` (`{names}`) VALUES (1,2);");
            assert!(
                native_row(&Sha256::new(), &sql, "INSERT INTO `t` (`a`,`b`) VALUES (").is_err()
            );
        }
    }
}
