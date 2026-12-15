#![cfg(unix)]
use myloader_rs::connection::Connection;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};
use tempfile::NamedTempFile;

fn parse(args: &str) -> Result<Connection, String> {
    let args = args
        .split_whitespace()
        .map(String::from)
        .collect::<Vec<_>>();
    let (connection, rest) = Connection::parse(&args)?;
    if !rest.is_empty() {
        return Err("extra option".into());
    }
    Ok(connection)
}

#[test]
fn reject_ambiguous_and_unverified_transports() {
    for args in [
        "--host example.org --port 3306",
        "--host localhost --port 3306",
        "--host 127.1 --port 3306 --ssl-ca /ca",
        "--host user@host --port 3306 --ssl-ca /ca",
        "--port 0",
        "--port 3306 --port 3306",
        "--socket relative",
        "--socket /s --port 3306",
        "--socket /s --ssl-ca /ca",
        "--port 3306 --ssl-cert /c --ssl-key /k",
        "--port 3306 --ssl-ca /ca --ssl-key /k",
        "--port 3306 --ssl-ca /ca --ssl-cert /c",
    ] {
        assert!(parse(args).is_err(), "{args}");
    }
}

#[test]
fn restricted_defaults_and_sanitized_child() {
    let file = NamedTempFile::new().unwrap();
    let args = format!("--defaults-file {}", file.path().display());
    let base = "[client]\nuser=demo\npassword=neverPrint=1\nport=3307\n";
    for extra in [
        "[mysql]\n",
        "!include /tmp/x",
        "user=demo",
        "ssl-mode=PREFERRED",
        "host=localhost",
        "password=x",
        "socket=/s",
        "host='quoted'",
        "host=server #extra",
    ] {
        fs::write(file.path(), format!("{base}{extra}")).unwrap();
        assert!(parse(&args).is_err());
    }
    fs::write(file.path(), base).unwrap();
    assert!(parse(&format!("{args} --port 3307")).is_err());
    assert!(parse(&args).unwrap().client(Some("login")).is_err());
    let client = parse(&format!(
        "{args} --host db.example --ssl-ca /a --ssl-cert /b --ssl-key /c"
    ))
    .unwrap()
    .client(None)
    .unwrap();
    let cmd = client.command();
    let argv = cmd
        .get_args()
        .map(|a| a.to_str().unwrap())
        .collect::<Vec<_>>();
    let path = argv[0].strip_prefix("--defaults-file=").unwrap();
    assert_ne!(std::path::Path::new(path), file.path());
    assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
    assert!(!format!("{cmd:?}").contains("neverPrint"));
    assert_eq!(
        &argv[1..],
        &[
            "--protocol=TCP",
            "--host=db.example",
            "--port=3307",
            "--ssl-mode=VERIFY_IDENTITY",
            "--ssl-ca=/a",
            "--ssl-cert=/b",
            "--ssl-key=/c"
        ]
    );
    drop(client);
    assert!(!std::path::Path::new(path).exists());
    fs::set_permissions(file.path(), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(parse(&args).is_err());
}

#[test]
fn dry_run_never_opens_defaults() {
    let result = Command::new(env!("CARGO_BIN_EXE_myloader-rs"))
        .env_clear()
        .args([
            "fixtures/shop",
            "--dry-run",
            "--defaults-file",
            "/nonexistent",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Usage:"));
}
