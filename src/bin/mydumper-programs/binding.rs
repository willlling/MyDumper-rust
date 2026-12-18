//! Programs-only archives bind all existing tables without storing table SQL
//! or rows. One ordered text-protocol scan per InnoDB table, in UTC.
use super::{Result, TableMap};
use myloader_rs::identifier;
use mysql::{prelude::Queryable, Conn, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

// The boolean records whether this table supports WHERE id = p.
pub type Bindings = BTreeMap<String, (bool, String, String)>;

fn integer(kind: &str) -> bool {
    matches!(
        kind,
        "tinyint" | "smallint" | "mediumint" | "int" | "bigint"
    )
}

pub fn fingerprint(c: &mut Conn, db: &str, t: &str, ddl: &str) -> Result<(bool, String, String)> {
    let columns: Vec<(String, String, String, String)> = c.exec(
        "SELECT column_name,data_type,column_type,extra FROM information_schema.columns
         WHERE BINARY table_schema=? AND BINARY table_name=? ORDER BY ordinal_position",
        (db, t),
    )?;
    let primary: Vec<String> = c.exec(
        "SELECT column_name FROM information_schema.key_column_usage
         WHERE BINARY table_schema=? AND BINARY table_name=? AND constraint_name='PRIMARY'
         ORDER BY ordinal_position",
        (db, t),
    )?;
    if primary.is_empty()
        || primary.iter().any(|key| {
            !columns
                .iter()
                .any(|(col, kind, _, _)| key == col && integer(kind))
        })
    {
        return Err("programs-only requires an explicit integer primary key".into());
    }
    let mut id = false;
    let mut shadow = false;
    for (col, kind, ty, extra) in &columns {
        if !identifier(col)
            || !matches!(extra.as_str(), "" | "auto_increment" | "DEFAULT_GENERATED")
            || !(integer(kind)
                || matches!(
                    kind.as_str(),
                    "decimal"
                        | "date"
                        | "time"
                        | "datetime"
                        | "timestamp"
                        | "varchar"
                        | "tinytext"
                        | "text"
                        | "mediumtext"
                        | "longtext"
                        | "binary"
                        | "varbinary"
                        | "tinyblob"
                        | "blob"
                        | "mediumblob"
                        | "longblob"
                ))
        {
            return Err("unsupported programs-only column".into());
        }
        id |= col == "id" && ty == "int";
        shadow |= col.eq_ignore_ascii_case("p");
    }
    // Fetch stored bytes for strings and exact text for decimal and temporal
    // types. Field markers distinguish NULL from empty and preserve boundaries.
    c.query_drop("SET character_set_results=binary")?;
    let mut data = Sha256::new_with_prefix(b"programs-only-v1 rows\0");
    let order = primary.join("`,`");
    let rows = c.query_iter(format!("SELECT * FROM `{db}`.`{t}` ORDER BY `{order}`"))?;
    if rows
        .columns()
        .as_ref()
        .iter()
        .map(|c| c.name_ref())
        .ne(columns.iter().map(|c| c.0.as_bytes()))
    {
        return Err("programs-only column mismatch".into());
    }
    for row in rows {
        data.update([2]);
        for value in row?.unwrap() {
            match value {
                Value::NULL => data.update([0]),
                Value::Bytes(bytes) => {
                    data.update([1]);
                    data.update((bytes.len() as u64).to_be_bytes());
                    data.update(bytes);
                }
                _ => return Err("unexpected row encoding".into()),
            }
        }
    }
    c.query_drop("SET character_set_results=utf8mb4")?;
    Ok((
        id && !shadow,
        hex::encode(Sha256::digest(ddl)),
        hex::encode(data.finalize()),
    ))
}

impl TableMap {
    pub fn supports_lookup(&self, t: &str) -> bool {
        match self {
            Self::Keys(keys) => keys.contains_key(t),
            Self::Existing(bindings) => bindings.get(t).is_some_and(|b| b.0),
        }
    }
    pub fn valid(&self) -> bool {
        use super::name;
        let digest = |s: &str| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        };
        match self {
            Self::Keys(keys) => {
                keys.len() <= 64
                    && keys.iter().all(|(t, ids)| {
                        name(t) && ids.len() <= 10000 && ids.windows(2).all(|p| p[0] < p[1])
                    })
            }
            Self::Existing(map) => {
                map.len() <= 64
                    && map
                        .iter()
                        .all(|(t, (_, ddl, rows))| name(t) && digest(ddl) && digest(rows))
            }
        }
    }
}

#[test]
fn lookup_eligibility_and_hashes_are_checked() {
    let digest = "a".repeat(64);
    let mut map = Bindings::from([("items".into(), (false, digest.clone(), digest.clone()))]);
    assert!(!TableMap::Existing(map.clone()).supports_lookup("items"));
    map.get_mut("items").unwrap().0 = true;
    let checked = TableMap::Existing(map.clone());
    assert!(checked.valid());
    assert!(checked.supports_lookup("items"));
    assert!(!checked.supports_lookup("missing"));
    map.get_mut("items").unwrap().2.pop();
    assert!(!TableMap::Existing(map).valid());
}
