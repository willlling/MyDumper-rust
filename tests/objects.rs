//! Offline coverage for the combined format, including archives whose
//! checksums are valid but whose contents cannot be safely staged.
use sha2::{Digest, Sha256};
use std::{fs, path::Path, process::Command};

const MODE: &str = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';\n";
const OPTIONS: &str = "ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;\n";
const DB: &str = "shop-schema-create.objects.native.sql";
const TABLE: &str = "shop.item-schema.objects.native.sql";
const DATA: &str = "shop.item.00000.objects.native.sql";
const INDEX: &str = "objects.manifest";
const FK: &str = ",\n  CONSTRAINT `link` FOREIGN KEY (`p`, `q`) REFERENCES `item` (`id`, `n`) ON DELETE SET NULL";
const VIEW: &str = r#"["CREATE ALGORITHM=UNDEFINED DEFINER=`owner`@`localhost` SQL SECURITY INVOKER VIEW `shop`.`v` AS select `shop`.`item`.`n` AS `n` from `shop`.`item`"]"#;
const TRIGGER: &str = r#"{"schema":"shop","entries":[{"table":"item","event":"INSERT","order":1,"name":"tr","body":"SET NEW.n=NEW.n+1","definer":"owner@localhost","mode":"","client":"utf8mb4","connection":"utf8mb4_bin","database":"utf8mb4_0900_ai_ci"}]}"#;

fn seal(dir: &Path) {
    let mut text = "mydumper-rs objects-v1 sha256\n".to_owned();
    for file in ["triggers.json", "views.json", DB, TABLE, DATA] {
        let data = fs::read(dir.join(file)).unwrap();
        text.push_str(&format!(
            "{:x} {} {file}\n",
            Sha256::digest(&data),
            data.len()
        ));
    }
    text.push_str("complete 5\n");
    fs::write(dir.join(INDEX), text).unwrap();
}

fn archive(dir: &Path, fk: bool, views: bool, triggers: bool) {
    let key = if fk { FK } else { "" };
    let db = format!("{MODE}CREATE DATABASE `shop` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci */ /*!80016 DEFAULT ENCRYPTION='N' */;\n");
    let ddl = format!("{MODE}CREATE TABLE `item` (\n  `id` int NOT NULL,\n  `n` int NOT NULL,\n  `p` int DEFAULT NULL,\n  `q` int DEFAULT NULL,\n  PRIMARY KEY (`id`,`n`),\n  KEY `idx` (`p`,`q`){key}\n) {OPTIONS}");
    let row = format!("{MODE}INSERT INTO `item` (`id`,`n`,`p`,`q`) VALUES (1,2,NULL,NULL);\n");
    fs::write(dir.join(DB), db).unwrap();
    fs::write(dir.join(TABLE), ddl).unwrap();
    fs::write(dir.join(DATA), row).unwrap();
    fs::write(dir.join("views.json"), if views { VIEW } else { "[]" }).unwrap();
    fs::write(
        dir.join("triggers.json"),
        if triggers {
            TRIGGER
        } else {
            r#"{"schema":"shop","entries":[]}"#
        },
    )
    .unwrap();
    seal(dir);
}

fn check(dir: &Path, flags: &[&str], success: bool) {
    let result = Command::new(env!("CARGO_BIN_EXE_myloader-rs"))
        .arg(dir)
        .arg("--dry-run")
        .args(flags)
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(if success { 0 } else { 1 }),
        "{flags:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn subsets_require_explicit_format() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    for bits in 0..8 {
        archive(path, bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
        check(path, &["--objects"], true);
    }
    for flag in ["--views", "--foreign-keys", "--triggers"] {
        check(path, &[flag], false);
        check(path, &[flag, "--objects"], false);
    }
    check(path, &[], false);
    fs::write(path.join("dump.partial"), "").unwrap();
    check(path, &["--objects"], false);
    for file in ["dump.partial", INDEX, "triggers.json", "views.json"] {
        fs::remove_file(path.join(file)).unwrap();
    }
    check(path, &[], false);
}

#[test]
fn reject_rehashed_invalid_dependencies_and_sql() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    for (file, old, new) in [
        (TABLE, "KEY `idx` (`p`,`q`)", "KEY `idx` (`q`,`p`)"),
        (TABLE, "`p` int", "`p` bigint"),
        (TABLE, "`p` int DEFAULT NULL", "`p` int NOT NULL"),
        (TABLE, "REFERENCES `item`", "REFERENCES `other`.`item`"),
        (
            TABLE,
            "`q` int DEFAULT NULL",
            "`q` int GENERATED ALWAYS AS (1) STORED",
        ),
        (TABLE, "KEY `idx`", "KEY `idx` /*!80000 INVISIBLE */"),
        (TABLE, "`id`,`n`", "`n`,`id`"),
        ("views.json", "`item`", "`v`"),
        ("views.json", "`owner`", "`other`"),
        ("triggers.json", "NEW.n+1", "NEW.missing+1"),
        ("triggers.json", "NEW.n+1", "NEW.n; CALL p()"),
        (DATA, "1,2", "1,ABS(2)"),
        (DATA, "1,2", "NULL,2"),
    ] {
        archive(path, true, true, true);
        let text = fs::read_to_string(path.join(file)).unwrap();
        assert!(text.contains(old));
        fs::write(path.join(file), text.replace(old, new)).unwrap();
        seal(path);
        check(path, &["--objects"], false);
    }
}
