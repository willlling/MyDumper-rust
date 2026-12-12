#![cfg(unix)]
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "myloader-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("dump")).unwrap();
        let client = path.join("mysql");
        fs::write(
            &client,
            r#"#!/bin/sh
set -eu
[ -z "${MYSQL_PWD+x}" ]
echo "$*" >> "$LOG"
case "$*" in
  *--execute=*) echo "${COUNT:-0}"; exit 0 ;;
esac
/bin/cat >> "$SQL"
if [ "${FAIL:-}" = yes ]; then
  echo "private diagnostic" >&2
  exit 17
fi
"#,
        )
        .unwrap();
        fs::set_permissions(client, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    fn add(&self, names: &[&str]) {
        for name in names {
            fs::write(self.0.join("dump").join(name), "SELECT 1;").unwrap();
        }
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_myloader-rs"));
        cmd.env_clear()
            .env("PATH", &self.0)
            .env("LOG", self.0.join("log"))
            .env("SQL", self.0.join("sql"));
        cmd
    }

    fn execute(&self) -> Command {
        let mut cmd = self.cli();
        cmd.args([
            "fixtures/shop",
            "--execute",
            "--port",
            "3307",
            "--login-path",
            "demo",
        ]);
        cmd
    }

    fn dry(&self) -> Output {
        self.cli().arg(self.0.join("dump")).output().unwrap()
    }
    fn log(&self) -> String {
        fs::read_to_string(self.0.join("log")).unwrap()
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn numeric_order_across_stages() {
    let s = Sandbox::new();
    let files = [
        "a-schema-create.sql",
        "z-schema-create.sql",
        "a.t-schema.sql",
        "z.b-schema.sql",
        "a.t.2.sql",
        "a.t.10.sql",
        "z.b.00000.sql",
    ];
    for name in files.iter().rev() {
        s.add(&[name]);
    }
    let out = s.dry();
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        stdout
            .lines()
            .skip(2)
            .map(|l| l.split_whitespace().last().unwrap())
            .collect::<Vec<_>>(),
        files
    );
    assert!(!s.0.join("log").exists());
}

#[test]
fn malformed_or_incomplete_dumps_fail() {
    for names in [
        &[][..],
        &["metadata"],
        &["a.t-schema.sql"],
        &["a-schema-create.sql", "a.t.1.sql"],
        &["mysql-schema-create.sql"],
        &[
            "a-schema-create.sql",
            "a.t-schema.sql",
            "a.t.1.sql",
            "a.t.01.sql",
        ],
        &["a-schema-create.sql", "a.t-schema.sql", "a.t.-1.sql"],
        &["a-schema-create.sql", "metadata.partial"],
        &["a-schema-create.sql", "a.t.1.sql.gz"],
        &["a-schema-create.sql", "A-schema-create.sql.zst"],
        &[
            "a-schema-create.sql",
            "a.t-schema.sql",
            "a.t.01.sql.gz",
            "a.t.1.sql.zst",
        ],
        &["a-schema-create.sql.gz.zst"],
        &["A-schema-create.sql", "a.t-schema.sql"],
    ] {
        let s = Sandbox::new();
        s.add(names);
        assert!(!s.dry().status.success(), "{names:?}");
    }
}

#[test]
fn rejects_case_collisions_where_files_can_coexist() {
    let s = Sandbox::new();
    s.add(&["A-schema-create.sql"]);
    if !s.0.join("dump/a-schema-create.sql").exists() {
        s.add(&["a-schema-create.sql"]);
        assert!(!s.dry().status.success());
    }
}

#[test]
fn rejects_symlinks_and_empty_files() {
    let s = Sandbox::new();
    let path = s.0.join("dump/a-schema-create.sql");
    fs::write(&path, "").unwrap();
    assert!(!s.dry().status.success());
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("../mysql", path).unwrap();
    assert!(!s.dry().status.success());
}

#[test]
fn requires_explicit_target() {
    let s = Sandbox::new();
    assert!(!s
        .cli()
        .args(["fixtures/shop", "--execute"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!s.0.join("log").exists());
}

#[test]
fn streams_exact_files_to_selected_database() {
    let s = Sandbox::new();
    assert!(s.execute().output().unwrap().status.success());
    let log = s.log();
    let calls: Vec<_> = log.lines().collect();
    assert_eq!(calls.len(), 5);
    assert!(calls[0].contains("--execute=SELECT COUNT"));
    assert!(!calls[1].contains("--database="));
    assert!(calls[2..].iter().all(|l| l.contains("--database=shop")));
    assert!(calls
        .iter()
        .all(|l| l.contains("--port=3307") && l.contains("--login-path=demo")));
    let expected = [
        "shop-schema-create.sql",
        "shop.items-schema.sql",
        "shop.items.00000.sql",
        "shop.items.00001.sql",
    ]
    .map(|n| fs::read(format!("fixtures/shop/{n}")).unwrap())
    .concat();
    assert_eq!(fs::read(s.0.join("sql")).unwrap(), expected);
}

#[test]
fn refuses_nonempty_instance() {
    let s = Sandbox::new();
    assert!(!s
        .execute()
        .env("COUNT", "1")
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(s.log().lines().count(), 1);
    assert!(!s.0.join("sql").exists());
}

#[test]
fn stops_on_failure_and_suppresses_client_output() {
    let s = Sandbox::new();
    let out = s.execute().env("FAIL", "yes").output().unwrap();
    assert!(!out.status.success());
    assert_eq!(s.log().lines().count(), 2);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("shop-schema-create.sql") && err.contains("17"));
    assert!(!err.contains("private diagnostic"));
}

fn compress(kind: &str, bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    if kind == "gz" {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    } else {
        zstd::encode_all(bytes, 1).unwrap()
    }
}

impl Sandbox {
    fn restore_dump(&self, threads: &str) -> Output {
        self.cli()
            .arg(self.0.join("dump"))
            .args([
                "--execute",
                "--port",
                "3307",
                "--login-path",
                "demo",
                "--threads",
                threads,
            ])
            .output()
            .unwrap()
    }
}

#[test]
fn mixed_streams_keep_schema_and_numeric_order() {
    let s = Sandbox::new();
    let dump = s.0.join("dump");
    fs::write(dump.join("a-schema-create.sql.gz"), compress("gz", b"db")).unwrap();
    fs::write(dump.join("a.t-schema.sql.zst"), compress("zst", b"table")).unwrap();
    let bytes = vec![42; 1024 * 1024];
    fs::write(dump.join("a.t.2.sql.gz"), compress("gz", &bytes)).unwrap();
    fs::write(dump.join("a.t.10.sql.zst"), compress("zst", b"end")).unwrap();
    assert!(s.restore_dump("4").status.success());
    assert_eq!(
        fs::read(s.0.join("sql")).unwrap(),
        [&b"dbtable"[..], &bytes, b"end"].concat()
    );
}

#[test]
fn broken_streams_stop_before_tables() {
    for kind in ["gz", "zst"] {
        let mut truncated = compress(kind, b"CREATE DATABASE a;");
        truncated.pop();
        for bad in [truncated, compress(kind, b""), b"invalid".to_vec()] {
            let s = Sandbox::new();
            let name = format!("a-schema-create.sql.{kind}");
            fs::write(s.0.join("dump").join(&name), bad).unwrap();
            s.add(&["a.t-schema.sql"]);
            let out = s.restore_dump("2");
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains(&name));
            assert!(!s.log().contains("--database="));
        }
    }
}

#[test]
fn invalid_threads_never_connect() {
    let s = Sandbox::new();
    s.add(&["a-schema-create.sql"]);
    for value in ["0", "33", "-1", "two"] {
        assert!(!s.restore_dump(value).status.success());
    }
    assert!(!s.0.join("log").exists());
}
