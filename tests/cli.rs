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
fn resume_requires_native_input_and_serial_execute() {
    let s = Sandbox::new();
    for mode in ["--resumable", "--resume"] {
        let args = [
            "fixtures/shop",
            "--execute",
            "--port",
            "3307",
            mode,
            "receipt",
        ];
        let out = s.cli().args(args).output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("requires a native dump"));
        let out = s
            .cli()
            .args(args)
            .args(["--threads", "2"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("Usage:"));
    }
    assert!(!s.0.join("log").exists());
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
            assert!(!s.0.join("log").exists());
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

#[test]
fn native_inventory_checked_before_client_start() {
    let s = Sandbox::new();
    let dir = s.0.join("dump");
    let names = [
        "a-schema-create.native.sql",
        "a.t-schema.native.sql",
        "a.t.0.native.sql",
    ];
    s.add(&names);
    s.add(&["dump.partial"]);
    myloader_rs::Plan::seal(&dir, 3).unwrap();
    assert!(s.dry().status.success());
    let reject = || {
        let out = s
            .cli()
            .arg(&dir)
            .args(["--execute", "--port", "3307", "--login-path", "demo"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!s.0.join("log").exists());
    };
    let chunk = dir.join(names[2]);
    fs::write(&chunk, "SELECT 2;").unwrap();
    reject();
    fs::write(&chunk, "S").unwrap();
    reject();
    fs::remove_file(&chunk).unwrap();
    reject();
    s.add(&[names[2], "a.t.1.native.sql"]);
    reject();
    fs::remove_file(dir.join("a.t.1.native.sql")).unwrap();
    let manifest = dir.join("mydumper-rs.manifest");
    let original = fs::read_to_string(&manifest).unwrap();
    for bad in [
        original.replace(names[2], "../other"),
        original.replace("v1", "v2"),
        original.replace("complete 3", ""),
    ] {
        fs::write(&manifest, bad).unwrap();
        reject();
    }
    fs::remove_file(&manifest).unwrap();
    reject();
    fs::write(&manifest, original).unwrap();
    s.add(&["dump.partial"]);
    reject();
}

#[test]
fn foreign_key_mode_is_explicit_and_exclusive() {
    use myloader_rs::Plan;

    let s = Sandbox::new();
    let dir = s.0.join("dump");
    s.add(&["dump.partial", "a-schema-create.fk.native.sql"]);
    fs::write(dir.join("a.t-schema.fk.native.sql"),
        "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';\nCREATE TABLE `t` (\n  `id` int,\n  PRIMARY KEY (`id`),\n  CONSTRAINT `rel` FOREIGN KEY (`id`) REFERENCES `t` (`id`)\n) ENGINE=InnoDB;\n").unwrap();
    assert_eq!(Plan::pending_foreign(&dir).unwrap().alters().count(), 1);
    Plan::seal(&dir, 2).unwrap();
    assert!(!s.dry().status.success());
    let run = |args: &str| {
        s.cli()
            .arg(&dir)
            .args(args.split_whitespace())
            .output()
            .unwrap()
    };
    assert!(run("--dry-run --foreign-keys --threads 4").status.success());
    for args in [
        "--foreign-keys --foreign-keys",
        "--execute --port 3307 --login-path demo --batch-native --foreign-keys",
        "--execute --port 3307 --login-path demo --foreign-keys --batch-native",
        "--execute --port 3307 --resume receipt --foreign-keys",
        "--execute --port 3307 --resumable --foreign-keys",
        "--execute --port 3307 --login-path demo --threads 4 --foreign-keys",
    ] {
        assert!(!run(args).status.success(), "{args}");
        assert!(!s.0.join("log").exists(), "{args}");
    }
    for (file, reason) in [
        ("metadata", "cannot include metadata"),
        ("a.t.1.native.sql", "mixed foreign key"),
    ] {
        s.add(&[file]);
        let out = run("--execute --port 3307 --login-path demo --foreign-keys");
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(reason));
        fs::remove_file(dir.join(file)).unwrap();
    }
    assert!(!s.0.join("log").exists());
}

#[test]
fn foreign_key_export_rejects_parallel_or_duplicate_modes_before_output() {
    let s = Sandbox::new();
    let dir = s.0.join("out");
    for flags in [
        "--foreign-keys --threads 2 --allow-global-read-lock",
        "--threads 2 --allow-global-read-lock --foreign-keys",
        "--compress gzip --foreign-keys --foreign-keys",
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_mydumper-rs"))
            .env_clear()
            .arg(&dir)
            .args(["--database", "a", "--port", "3307", "--rows-per-file", "1"])
            .args(flags.split_whitespace())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{flags}");
        assert!(!dir.exists());
    }
}

#[test]
fn native_export_rejects_unsafe_names_and_existing_directories_offline() {
    let s = Sandbox::new();
    let run = |name: &str, db: &str| {
        Command::new(env!("CARGO_BIN_EXE_mydumper-rs"))
            .env_clear()
            .arg(s.0.join(name))
            .args(["--database", db, "--port", "3307", "--rows-per-file", "10"])
            .output()
            .unwrap()
    };
    for db in ["../x", "a`b", "sys", "MySQL", ""] {
        assert!(!run("new", db).status.success());
        assert!(!s.0.join("new").exists());
    }
    s.add(&["existing"]);
    assert!(!run("dump", "shop").status.success());
    assert_eq!(fs::read_dir(s.0.join("dump")).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(s.0.join("dump/existing")).unwrap(),
        "SELECT 1;"
    );
    assert!(!run("new", "shop").status.success());
    assert!(s.0.join("new/dump.partial").exists());
}

#[test]
fn compression_options_rejected_before_directory_creation() {
    let s = Sandbox::new();
    let dir = s.0.join("new");
    for extra in [
        "--compress",
        "--compress gz",
        "--compress none",
        "--compress gzip --compress zstd",
        "--compress gzip --threads 2",
        "--compress zstd --allow-global-read-lock",
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_mydumper-rs"))
            .env_clear()
            .arg(&dir)
            .args([
                "--database",
                "shop",
                "--port",
                "3307",
                "--rows-per-file",
                "2",
            ])
            .args(extra.split_whitespace())
            .output()
            .unwrap();
        assert!(!out.status.success() && !dir.exists(), "{extra}");
    }
}

#[test]
fn native_streams_verified_even_with_matching_manifest() {
    use myloader_rs::{
        compression::{Compression, Stream},
        Plan,
    };
    use sha2::{Digest, Sha256};
    use std::io::Write;

    for mode in [Compression::Gzip, Compression::Zstd] {
        let s = Sandbox::new();
        let dir = s.0.join("dump");
        s.add(&["dump.partial"]);
        let mut manifest = String::from("mydumper-rs v1 sha256\n");
        let mut expected = Vec::new();
        let mut chunk = String::new();
        for (stem, sql) in [
            ("a-schema-create", "db"),
            ("a.t-schema", "table"),
            ("a.t.00000", "first"),
            ("a.t.00001", "last"),
        ] {
            chunk = format!("{stem}.native.sql{}", mode.suffix());
            let mut out = mode.writer(Vec::new()).unwrap();
            out.write_all(sql.as_bytes()).unwrap();
            let bytes = Stream::finish(out).unwrap();
            fs::write(dir.join(&chunk), &bytes).unwrap();
            expected.extend_from_slice(sql.as_bytes());
            manifest.push_str(&format!(
                "{:x} {} {chunk}\n",
                Sha256::digest(&bytes),
                bytes.len()
            ));
        }
        let path = dir.join(&chunk);
        let index = dir.join("mydumper-rs.manifest");
        let original = fs::read(&path).unwrap();
        let mut corrupt = original.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        fs::write(&path, &corrupt).unwrap();
        assert!(Plan::seal(&dir, 4).is_err());
        assert!(dir.join("dump.partial").exists() && !index.exists());
        fs::write(&path, &original).unwrap();
        Plan::seal(&dir, 4).unwrap();
        manifest.push_str("complete 4\n");
        assert_eq!(fs::read_to_string(&index).unwrap(), manifest);
        assert!(s.dry().status.success());
        fs::remove_file(&index).unwrap();
        assert!(!s.dry().status.success());
        let mut truncated = original.clone();
        truncated.pop();
        for bad in [
            corrupt,
            truncated,
            b"plain".to_vec(),
            [original.clone(), vec![1]].concat(),
        ] {
            fs::write(&path, &bad).unwrap();
            let matching = manifest.replace(
                &format!("{:x} {} {chunk}", Sha256::digest(&original), original.len()),
                &format!("{:x} {} {chunk}", Sha256::digest(&bad), bad.len()),
            );
            fs::write(&index, matching).unwrap();
            assert!(!s.dry().status.success());
            let out = s.restore_dump("2");
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains(&chunk));
            assert!(!s.0.join("log").exists());
        }
        fs::write(&path, original).unwrap();
        fs::write(&index, manifest).unwrap();
        assert!(s.restore_dump("2").status.success());
        assert_eq!(fs::read(s.0.join("sql")).unwrap(), expected);
    }
}

#[test]
fn stripped_or_swapped_compression_suffix_never_starts_mysql() {
    for (kind, suffix) in [("gz", ""), ("zst", ""), ("gz", ".zst"), ("zst", ".gz")] {
        let s = Sandbox::new();
        s.add(&["a-schema-create.sql", "a.t-schema.sql"]);
        fs::write(
            s.0.join(format!("dump/a.t.0.sql{suffix}")),
            compress(kind, b"row"),
        )
        .unwrap();
        assert!(!s.dry().status.success());
        assert!(!s.restore_dump("1").status.success());
        assert!(!s.0.join("log").exists());
    }
}

#[test]
fn append_is_explicit_serial_and_native_only() {
    let s = Sandbox::new();
    let base = [
        "fixtures/shop",
        "--execute",
        "--port",
        "3307",
        "--append-native",
    ];
    let out = s.cli().args(base).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("sealed native dump"));
    for extra in [
        "--views",
        "--host example.invalid",
        "--ssl-mode=VERIFY_IDENTITY",
        "--threads 1",
        "--resume receipt",
        "--resumable receipt",
        "--batch-native",
        "--login-path test",
        "--foreign-keys",
        "--dry-run",
        "-B copy",
        "--append-native",
    ] {
        let common = &base[..4];
        for flags in [
            format!("--append-native {extra}"),
            format!("{extra} --append-native"),
        ] {
            let out = s
                .cli()
                .args(common)
                .args(flags.split_whitespace())
                .output()
                .unwrap();
            assert!(!out.status.success(), "{flags}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("Usage:"),
                "{flags}"
            );
        }
    }
    assert!(!s.0.join("log").exists());
}
