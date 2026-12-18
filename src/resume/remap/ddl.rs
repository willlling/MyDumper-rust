//! Accept a subset of MySQL 8 SHOW CREATE. Keep the original bytes of
//! every accepted table body, including string literals and comments.
use myloader_rs::identifier;

pub(in crate::resume) fn database(sql: &str, source: &str, target: &str) -> Option<String> {
    let options = sql.strip_prefix(&format!("CREATE DATABASE `{source}` "))?;
    let rest = options.strip_prefix("/*!40100 DEFAULT CHARACTER SET utf8mb4")?;
    let (collation, tail) = rest.split_once(" */")?;
    if !(collation.is_empty() || collation.strip_prefix(" COLLATE ").is_some_and(identifier))
        || !matches!(
            tail,
            "" | " /*!80016 DEFAULT ENCRYPTION='N' */" | " /*!80016 DEFAULT ENCRYPTION='Y' */"
        )
    {
        return None;
    }
    Some(format!("CREATE DATABASE `{target}` {options}"))
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

// sql_mode explicitly enables backslash escapes. Consume one whole quoted
// literal, including doubled quotes, without interpreting its contents.
fn string(s: &str) -> Option<&str> {
    let mut chars = s.strip_prefix('\'')?.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next()?;
            }
            '\'' if chars.as_str().starts_with('\'') => {
                chars.next()?;
            }
            '\'' => return Some(chars.as_str()),
            _ => {}
        }
    }
    None
}

fn word(s: &str) -> (&str, &str) {
    s.split_once(' ').unwrap_or((s, ""))
}

fn column(line: &str) -> Option<()> {
    let (name, spec) = line.strip_prefix('`')?.split_once("` ")?;
    if !identifier(name) {
        return None;
    }
    let (ty, mut rest) = word(spec);
    let kind = if let Some((kind, args)) = ty.split_once('(') {
        if !args.strip_suffix(')')?.split(',').all(digits) {
            return None;
        }
        kind
    } else {
        ty
    };
    if !matches!(
        kind,
        "tinyint"
            | "smallint"
            | "mediumint"
            | "int"
            | "bigint"
            | "decimal"
            | "char"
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
            | "date"
            | "datetime"
            | "timestamp"
            | "time"
            | "json"
            | "bit"
            | "year"
    ) {
        return None;
    }
    while !rest.is_empty() {
        let (keyword, tail) = word(rest);
        rest = match keyword {
            "unsigned" | "NOT" | "NULL" | "AUTO_INCREMENT" => tail,
            "CHARACTER" => tail.strip_prefix("SET utf8mb4 ")?,
            "COLLATE" => {
                let (name, tail) = word(tail);
                if !identifier(name) {
                    return None;
                }
                tail
            }
            "COMMENT" => return string(tail)?.is_empty().then_some(()),
            "DEFAULT" if tail.starts_with('\'') => {
                let after = string(tail)?;
                after.strip_prefix(' ').unwrap_or(after)
            }
            "DEFAULT" | "ON" => {
                let (value, tail) = word(if keyword == "ON" {
                    tail.strip_prefix("UPDATE ")?
                } else {
                    tail
                });
                if !(matches!(value, "NULL" | "CURRENT_TIMESTAMP")
                    || value
                        .strip_prefix("CURRENT_TIMESTAMP(")
                        .and_then(|v| v.strip_suffix(')'))
                        .is_some_and(digits))
                {
                    return None;
                }
                tail
            }
            _ => return None,
        }
    }
    Some(())
}

fn index(line: &str) -> Option<()> {
    let keys = if let Some(keys) = line.strip_prefix("PRIMARY KEY (") {
        keys
    } else {
        let (name, keys) = line
            .strip_prefix("UNIQUE ")
            .unwrap_or(line)
            .strip_prefix("KEY `")?
            .split_once("` (")?;
        if !identifier(name) {
            return None;
        }
        keys
    };
    for key in keys.strip_suffix(')')?.split(',') {
        if !identifier(key.strip_prefix('`')?.strip_suffix('`')?) {
            return None;
        }
    }
    Some(())
}

pub(in crate::resume) fn table(sql: &str, name: &str) -> Option<()> {
    let (body, options) = sql
        .strip_prefix(&format!("CREATE TABLE `{name}` (\n  "))?
        .split_once("\n) ENGINE=InnoDB ")?;
    if !body.starts_with('`') {
        return None;
    }
    for line in body.split(",\n  ") {
        if line.starts_with('`') {
            column(line)?
        } else {
            index(line)?
        }
    }
    let mut rest = options;
    if let Some(counter) = rest.strip_prefix("AUTO_INCREMENT=") {
        let (value, tail) = word(counter);
        if !digits(value) {
            return None;
        }
        rest = tail;
    }
    let (charset, mut rest) = word(rest.strip_prefix("DEFAULT CHARSET=")?);
    if charset != "utf8mb4" {
        return None;
    }
    if let Some(collation) = rest.strip_prefix("COLLATE=") {
        let (value, tail) = word(collation);
        if !identifier(value) {
            return None;
        }
        rest = tail;
    }
    if rest.is_empty() {
        return Some(());
    }
    string(rest.strip_prefix("COMMENT=")?)?
        .is_empty()
        .then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_change_database_identifier() {
        let options="/*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_bin */ /*!80016 DEFAULT ENCRYPTION='N' */";
        let sql = format!("CREATE DATABASE `shop` {options}");
        assert_eq!(
            database(&sql, "shop", "copy").unwrap(),
            format!("CREATE DATABASE `copy` {options}")
        );
        assert!(database(&sql, "wrong", "copy").is_none());
        for suffix in [
            " /*!50000 DROP DATABASE business */",
            "; USE shop",
            " IF NOT EXISTS",
        ] {
            assert!(database(&format!("{sql}{suffix}"), "shop", "copy").is_none());
        }
    }

    #[test]
    fn literal_and_identifier_boundaries() {
        let ddl="CREATE TABLE `shop` (\n  `shop` varchar(80) DEFAULT 'shop''s' COMMENT '`shop`.`shop`',\n  KEY `shop` (`shop`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='shop'";
        assert!(table(ddl, "shop").is_some());
        for bad in [
            ddl.replace("TABLE `shop`", "TABLE `shop`.`shop`"),
            ddl.replace(
                "KEY `shop` (`shop`)",
                "FOREIGN KEY (`shop`) REFERENCES `shop`.`t` (`id`)",
            ),
            ddl.replace("'shop''s'", "(shop.f())"),
            ddl.replace("ENGINE=InnoDB", "ENGINE=MyISAM"),
            format!("{ddl} AS SELECT * FROM shop.t"),
            format!("{ddl} /*!50000 USE shop */"),
        ] {
            assert!(table(&bad, "shop").is_none(), "{bad}");
        }
    }
}
