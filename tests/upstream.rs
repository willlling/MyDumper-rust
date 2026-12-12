use myloader_rs::Plan;
use std::fs;

#[test]
fn legacy_metadata_signals() {
    let dir = std::env::temp_dir().join(format!("upstream-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("a-schema-create.sql"), "CREATE DATABASE a;").unwrap();
    let check = |text: &str| {
        fs::write(dir.join("metadata"), text).unwrap();
        Plan::scan(&dir).is_ok()
    };
    assert!(check("[config]\nquote_character = BACKTICK\n"));
    assert!(check("# Started dump at: start\n# Finished dump at: end\n"));
    assert!(!check("Started dump at: start\n"));
    assert!(!check("# Started dump at: start\n# Finished dump at: \n"));
    assert!(!check("is_view = 1\n"));
    assert!(!check("is_sequence = 1\n"));
    assert!(!check("local-infile = 1\n"));
    assert!(!check(""));
    assert!(!check(&"x".repeat(1024 * 1024)));
    fs::remove_dir_all(dir).unwrap();
}
