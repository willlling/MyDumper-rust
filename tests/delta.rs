#![cfg(unix)]
use myloader_rs::Plan;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::symlink,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Case(PathBuf);
impl Drop for Case {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
impl Case {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "delta-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn seal(&self, dir: &str, files: &[(&str, &str)]) {
        let d = self.0.join(dir);
        fs::create_dir(&d).unwrap();
        fs::write(d.join("dump.partial"), "").unwrap();
        for (name, body) in files {
            fs::write(d.join(format!("{name}.native.sql")), body).unwrap();
        }
        Plan::seal(&d, files.len()).unwrap();
    }
    fn run(&self, args: [&str; 4], ok: bool) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_mydumper-delta"))
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            ok,
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
    fn reject(&self, args: [&str; 4]) {
        self.run(args, false);
        let out = self.0.join(args[3]);
        assert!(Plan::scan(&out).is_err());
        assert!(!out.join("delta.complete").exists());
    }
    fn files(&self, dir: &str) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(self.0.join(dir))
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().into_string().unwrap(),
                    fs::read(e.path()).unwrap(),
                )
            })
            .collect()
    }
    fn pair(&self) {
        for (dir, data) in [("a", "old"), ("b", "new")] {
            self.seal(
                dir,
                &[
                    ("db-schema-create", "db"),
                    ("db.t-schema", "ddl"),
                    ("db.t.9", data),
                ],
            );
        }
        self.run(["pack", "a", "b", "d"], true);
    }
}

#[test]
fn unchanged_and_sparse_chain() {
    let c = Case::new();
    c.seal(
        "a",
        &[
            ("db-schema-create", "db"),
            ("db.t-schema", "ddl"),
            ("db.t.2", "old"),
            ("db.t.100000", "keep"),
            ("db.u-schema", "drop"),
            ("db.u.1", "drop"),
        ],
    );
    c.seal(
        "b",
        &[
            ("db-schema-create", "db"),
            ("db.t-schema", "ddl"),
            ("db.t.2", "new"),
            ("db.t.7", "hole"),
            ("db.t.100000", "keep"),
            ("db.v-schema", "empty"),
        ],
    );
    c.seal(
        "c",
        &[
            ("db-schema-create", "db"),
            ("db.t-schema", "alter"),
            ("db.v-schema", "empty"),
            ("db.v.3", "insert"),
        ],
    );
    assert!(c
        .run(["pack", "a", "a", "same"], true)
        .contains("written_sql_bytes=0"));
    assert_eq!(c.files("same").len(), 2);
    c.run(["materialize", "a", "same", "aa"], true);
    assert_eq!(c.files("a"), c.files("aa"));
    assert_eq!(
        c.run(["pack", "a", "b", "ab"], true).trim(),
        "reused_sql_bytes=9 written_sql_bytes=12"
    );
    assert_eq!(c.files("ab").len(), 5);
    c.run(["pack", "b", "c", "bc"], true);
    c.reject(["materialize", "a", "bc", "wrong"]);
    c.run(["materialize", "aa", "ab", "bb"], true);
    c.run(["materialize", "bb", "bc", "cc"], true);
    for (src, out) in [("b", "bb"), ("c", "cc")] {
        Plan::scan(&c.0.join(out)).unwrap();
        assert_eq!(c.files(src), c.files(out));
    }
}

#[test]
fn reject_bad_inputs_and_aliases() {
    let c = Case::new();
    c.pair();
    c.seal("other", &[("other-schema-create", "db")]);
    c.reject(["pack", "a", "other", "out"]);
    let before = c.files("a");
    c.run(["pack", "a", "b", "a"], false);
    c.run(["materialize", "a", "d", "a/nested"], false);
    symlink(c.0.join("a"), c.0.join("alias")).unwrap();
    c.reject(["pack", "alias", "b", "out"]);
    c.reject(["pack", "alias/", "b", "out"]);
    c.run(["materialize", "a", "d", "alias"], false);
    assert_eq!(before, c.files("a"));
    let path = c.0.join("b/db.t.9.native.sql");
    let link = c.0.join("backup");
    fs::hard_link(&path, &link).unwrap();
    c.reject(["pack", "a", "b", "out"]);
    fs::remove_file(&path).unwrap();
    symlink(&link, &path).unwrap();
    c.reject(["pack", "a", "b", "out"]);
    fs::remove_file(&path).unwrap();
    fs::rename(link, &path).unwrap();
    fs::write(c.0.join("a/dump.partial"), "").unwrap();
    c.reject(["pack", "a", "b", "out"]);
    c.reject(["materialize", "a", "d", "out"]);
    fs::remove_file(c.0.join("a/dump.partial")).unwrap();
    fs::write(path, "bad").unwrap();
    c.reject(["pack", "a", "b", "out"]);
    c.reject(["pack", "b", "a", "out"]);
}

#[test]
fn recomputed_digest_cannot_bypass_native_validation() {
    use sha2::{Digest, Sha256};
    for replacement in [
        "../escape.native.sql",
        "db.t.x.native.sql",
        "other.t.9.native.sql",
    ] {
        let c = Case::new();
        c.pair();
        let d = c.0.join("d");
        let path = d.join("target.manifest");
        let original = fs::read_to_string(&path).unwrap();
        let forged = original.replace("db.t.9.native.sql", replacement);
        fs::write(path, &forged).unwrap();
        let seal = d.join("delta.complete");
        let body = fs::read_to_string(&seal).unwrap().replace(
            &hex::encode(Sha256::digest(original)),
            &hex::encode(Sha256::digest(forged)),
        );
        fs::write(seal, body).unwrap();
        if !replacement.contains('/') {
            fs::rename(d.join("db.t.9.native.sql"), d.join(replacement)).unwrap();
        }
        c.reject(["materialize", "a", "d", "out"]);
        assert!(!c.0.join("escape.native.sql").exists());
    }
}

#[test]
fn reject_damaged_delta() {
    for name in ["target.manifest", "delta.complete", "db.t.9.native.sql"] {
        for damage in ["missing", "truncated", "flip", "link"] {
            let c = Case::new();
            c.pair();
            let path = c.0.join("d").join(name);
            let mut data = fs::read(&path).unwrap();
            match damage {
                "missing" => fs::remove_file(path).unwrap(),
                "truncated" => fs::write(path, &data[..1]).unwrap(),
                "flip" => {
                    data[0] ^= 1;
                    fs::write(path, data).unwrap();
                }
                _ => {
                    let link = c.0.join("link");
                    fs::rename(&path, &link).unwrap();
                    symlink(link, path).unwrap();
                }
            }
            c.reject(["materialize", "a", "d", "out"]);
        }
    }
    for extra in ["dump.partial", "db-schema-create.native.sql", "junk"] {
        let c = Case::new();
        c.pair();
        fs::write(c.0.join("d").join(extra), "db").unwrap();
        c.reject(["materialize", "a", "d", "out"]);
    }
}
