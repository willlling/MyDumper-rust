use myloader_rs::{locked, Plan};
use std::{fs, process::Command};

#[test]
fn locked_names_require_a_separate_verified_inventory() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    fs::write(dir.join("dump.partial"), []).unwrap();
    for stem in [
        "shop-schema-create",
        "shop.items-schema",
        "shop.items.00000",
    ] {
        fs::write(dir.join(format!("{stem}{}", locked::SUFFIX)), "SELECT 1;").unwrap();
    }
    locked::seal(dir, 3).unwrap();
    let plan = locked::scan(dir).unwrap();
    assert!(plan
        .verified_manifest()
        .unwrap()
        .starts_with(b"mydumper-rs v1 sha256\n"));
    assert!(Plan::scan(dir).is_err());
    assert!(Plan::scan_foreign(dir).is_err());
    let loader = |flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_myloader-rs"))
            .arg(dir)
            .args(flags)
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(loader(&["--restore-locked-exclusive"]));
    assert!(!loader(&[]));
    assert!(!loader(&["--restore-locked-exclusive", "--threads", "1"]));
    fs::write(dir.join("metadata"), "position").unwrap();
    assert!(locked::scan(dir).is_err());
    fs::remove_file(dir.join("metadata")).unwrap();
    fs::write(dir.join("shop.items.00000.locked.native.sql"), "SELECT 2;").unwrap();
    assert!(locked::scan(dir).is_err());
    fs::remove_file(dir.join("mydumper-rs.manifest")).unwrap();
    assert!(locked::scan(dir).is_err());
    assert!(Plan::scan(dir).is_err());
}

#[test]
fn ordinary_or_mixed_files_cannot_be_sealed_as_locked() {
    for suffix in [".native.sql", ".fk.native.sql", ".sql"] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        fs::write(dir.join("dump.partial"), []).unwrap();
        fs::write(
            dir.join("shop-schema-create.locked.native.sql"),
            "SELECT 1;",
        )
        .unwrap();
        fs::write(dir.join(format!("shop.items-schema{suffix}")), "SELECT 1;").unwrap();
        assert!(locked::seal(dir, 2).is_err());
        assert!(dir.join("dump.partial").exists());
        assert!(!dir.join("mydumper-rs.manifest").exists());
    }
}
