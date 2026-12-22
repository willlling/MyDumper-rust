pub mod compression;
pub mod connection;
pub mod derived;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read, Write},
    path::Path,
};

#[path = "locked_files.rs"]
pub mod locked;
pub mod native;
pub mod spatial;

/// Separate inventory and catalog for staged trigger restores.
pub mod triggers;

pub const MAX_FILES: usize = 100_000;
const MANIFEST: &str = "mydumper-rs.manifest";
const NATIVE: &str = ".native.sql";

pub mod foreign;
pub mod views;

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Step {
    Database(String),
    Table(String, String),
    Data(String, String, u64),
}

#[derive(Default)]
pub struct Plan {
    files: BTreeMap<Step, String>,
    metadata: bool,
    views: bool,
    native: bool,
    verified: Option<Vec<u8>>,
}

pub fn identifier(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

pub fn database(s: &str) -> bool {
    identifier(s)
        && !matches!(
            s.to_ascii_lowercase().as_str(),
            "mysql" | "sys" | "information_schema" | "performance_schema"
        )
}

fn sql_name(name: &str) -> &str {
    name.strip_suffix(".gz")
        .or_else(|| name.strip_suffix(".zst"))
        .unwrap_or(name)
}

fn parse(name: &str) -> Option<Step> {
    let sql = sql_name(name);
    let base = sql
        .strip_suffix(NATIVE)
        .or_else(|| sql.strip_suffix(".sql"))?;
    if let Some(db) = base.strip_suffix("-schema-create") {
        return identifier(db).then(|| Step::Database(db.into()));
    }
    let (db, rest) = base.split_once('.')?;
    if !identifier(db) {
        return None;
    }
    if let Some(t) = rest.strip_suffix("-schema") {
        return identifier(t).then(|| Step::Table(db.into(), t.into()));
    }
    let (t, n) = rest.split_once('.')?;
    if !identifier(t) || !n.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(Step::Data(db.into(), t.into(), n.parse().ok()?))
}

impl Plan {
    pub fn seal(dir: &Path, written: usize) -> io::Result<()> {
        Self::seal_snapshot(dir, written, None)
    }

    pub fn seal_snapshot(dir: &Path, written: usize, metadata: Option<&str>) -> io::Result<()> {
        if let Some(text) = metadata {
            let mut f = fs::File::create_new(dir.join("metadata"))?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        Self::publish(dir, written, None, metadata)?;
        fs::remove_file(dir.join("dump.partial"))
    }

    /// Check and sync the canonical manifest. The caller removes dump.partial
    /// only after all output directory entries have been persisted.
    pub fn write_pending_manifest(
        dir: &Path,
        written: usize,
        expected: Option<&[u8]>,
    ) -> io::Result<()> {
        Self::publish(dir, written, expected, None)
    }

    fn publish(
        dir: &Path,
        written: usize,
        expected: Option<&[u8]>,
        metadata: Option<&str>,
    ) -> io::Result<()> {
        let plan = Self::inventory(dir, true).map_err(io::Error::other)?;
        plan.publish_inventory(dir, written, expected, metadata)
    }

    fn publish_inventory(
        &self,
        dir: &Path,
        written: usize,
        expected: Option<&[u8]>,
        metadata: Option<&str>,
    ) -> io::Result<()> {
        if !self.native
            || self.files.len() != written
            || (expected.is_none() && self.metadata != metadata.is_some())
        {
            return Err(io::Error::other("unexpected output inventory"));
        }
        self.validate_streams(dir)?;
        let bytes = self.manifest(dir, metadata)?;
        if expected.is_some_and(|target| target != bytes) {
            return Err(io::Error::other(
                "reconstructed manifest or SHA-256 mismatch",
            ));
        }
        let mut file = fs::File::create_new(dir.join(MANIFEST))?;
        file.write_all(&bytes)?;
        file.sync_all()
    }

    pub fn scan(dir: &Path) -> Result<Self, String> {
        Self::scan_mode(dir, false, false)
    }

    pub fn scan_foreign(dir: &Path) -> Result<(Self, foreign::ForeignKeys), String> {
        let plan = Self::scan_mode(dir, true, false)?;
        let keys = foreign::ForeignKeys::read(dir, &plan)?;
        Ok((plan, keys))
    }

    pub fn scan_views(dir: &Path) -> Result<(Self, foreign::ForeignKeys, views::Views), String> {
        let plan = Self::scan_mode(dir, false, true)?;
        let keys = foreign::ForeignKeys::read(dir, &plan)?;
        let views = views::Views::read(dir, &keys)?;
        Ok((plan, keys, views))
    }

    pub fn pending_foreign(dir: &Path) -> Result<foreign::ForeignKeys, String> {
        let plan = Self::inventory(dir, true)?;
        plan.require_mode(!plan.views, plan.views)?;
        foreign::ForeignKeys::read(dir, &plan)
    }

    fn require_mode(&self, foreign: bool, views: bool) -> Result<(), String> {
        if self.views != views {
            return Err("view files require matching --views mode".into());
        }
        if self
            .files
            .values()
            .any(|n| sql_name(n).ends_with(".fk.native.sql") != foreign)
        {
            return Err("foreign key files require matching --foreign-keys mode".into());
        }
        Ok(())
    }

    fn scan_mode(dir: &Path, foreign: bool, views: bool) -> Result<Self, String> {
        let mut plan = Self::inventory(dir, false)?;
        plan.require_mode(foreign, views)?;
        if plan.native {
            plan.verify_native(dir)?;
        }
        plan.validate_streams(dir).map_err(|e| e.to_string())?;
        Ok(plan)
    }

    fn verify_native(&mut self, dir: &Path) -> Result<(), String> {
        let expected = self.manifest(dir, None).map_err(|e| e.to_string())?;
        let mut actual = Vec::new();
        fs::File::open(dir.join(MANIFEST))
            .and_then(|f| f.take(expected.len() as u64 + 1).read_to_end(&mut actual))
            .map_err(|e| format!("missing or unreadable native manifest: {e}"))?;
        if actual != expected {
            return Err("native manifest or SHA-256 mismatch".into());
        }
        self.verified = Some(expected);
        Ok(())
    }

    fn validate_streams(&self, dir: &Path) -> io::Result<()> {
        for name in self.files.values() {
            let size = compression::input(&dir.join(name))
                .and_then(|mut stream| io::copy(&mut stream, &mut io::sink()))
                .map_err(|e| io::Error::other(format!("{name}: stream failed: {e}")))?;
            if size == 0 {
                return Err(io::Error::other(format!("{name}: empty SQL stream")));
            }
        }
        Ok(())
    }

    // Reconstruct the canonical inventory from validated filenames only.
    // No path from an untrusted manifest is ever opened.
    fn manifest(&self, dir: &Path, captured: Option<&str>) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if self.views {
            let data = views::bytes(dir)?;
            writeln!(
                bytes,
                "mydumper-rs v3 sha256\n{:x} {} views.json",
                Sha256::digest(&data),
                data.len()
            )?;
        } else if self.metadata {
            let mut data = Vec::new();
            fs::File::open(dir.join("metadata"))?
                .take(1_048_577)
                .read_to_end(&mut data)?;
            if data.is_empty()
                || data.len() > 1_048_576
                || captured.is_some_and(|s| s.as_bytes() != data)
            {
                return Err(io::Error::other("invalid snapshot metadata"));
            }
            writeln!(
                bytes,
                "mydumper-rs v2 sha256\n{:x} {} metadata",
                Sha256::digest(&data),
                data.len()
            )?;
        } else {
            writeln!(bytes, "mydumper-rs v1 sha256")?;
        }
        for name in self.files.values() {
            let mut hash = Sha256::new();
            let size = io::copy(&mut fs::File::open(dir.join(name))?, &mut hash)?;
            writeln!(bytes, "{:x} {size} {name}", hash.finalize())?;
        }
        writeln!(
            bytes,
            "complete {}",
            self.files.len() + usize::from(self.metadata || self.views)
        )?;
        Ok(bytes)
    }

    fn inventory(dir: &Path, sealing: bool) -> Result<Self, String> {
        Self::inventory_mode(dir, sealing, false)
    }

    fn inventory_mode(dir: &Path, sealing: bool, locked: bool) -> Result<Self, String> {
        let mut files = BTreeMap::new();
        let mut native = false;
        let mut metadata = false;
        let mut foreign = None;
        let mut views = false;
        let mut names = BTreeSet::new();
        for result in fs::read_dir(dir).map_err(|e| format!("cannot scan {dir:?}: {e}"))? {
            let entry = result.map_err(|e| e.to_string())?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF8 filename")?;
            if !entry.file_type().map_err(|e| e.to_string())?.is_file() {
                return Err(format!("expected regular file: {name:?}"));
            }
            if sealing && name == "dump.partial" {
                continue;
            }
            if name == "views.json" {
                views = true;
                continue;
            }
            if name == MANIFEST {
                native = true;
                continue;
            }
            native |= sql_name(&name).ends_with(NATIVE);
            if name == "metadata" {
                metadata = true;
                continue;
            }
            if files.len() >= MAX_FILES {
                return Err(format!("more than {MAX_FILES} SQL files"));
            }
            let stem = sql_name(&name)
                .strip_suffix(".fk.native.sql")
                .or_else(|| sql_name(&name).strip_suffix(".views.native.sql"));
            if foreign
                .replace(stem.is_some())
                .is_some_and(|mode| mode != stem.is_some())
            {
                return Err("mixed foreign key and ordinary files".into());
            }
            let stem = if locked {
                Some(
                    sql_name(&name)
                        .strip_suffix(locked::SUFFIX)
                        .ok_or("expected only locked files")?,
                )
            } else {
                stem
            };
            let step = stem
                .map_or_else(|| parse(&name), |s| parse(&format!("{s}.native.sql")))
                .ok_or_else(|| format!("unsupported or invalid file: {name:?}"))?;
            match &step {
                Step::Database(db) if !database(db) => {
                    return Err(format!("reserved database: {db}"))
                }
                Step::Database(_) | Step::Table(..)
                    if !names.insert(sql_name(&name).to_ascii_lowercase()) =>
                {
                    return Err(format!("case collision: {name}"))
                }
                _ => {}
            }
            let file = fs::File::open(entry.path()).map_err(|e| format!("{name}: {e}"))?;
            if file.metadata().map_err(|e| e.to_string())?.len() == 0 {
                return Err(format!("empty SQL file: {name}"));
            }
            if let Some(old) = files.insert(step, name.clone()) {
                return Err(format!("duplicate chunk: {old} and {name}"));
            }
        }
        if files.is_empty() {
            return Err("no SQL files".into());
        }
        if files
            .values()
            .any(|n| sql_name(n).ends_with(".views.native.sql") != views)
        {
            return Err("invalid view inventory".into());
        }
        if metadata && foreign == Some(true) {
            return Err("foreign key files cannot include metadata".into());
        }
        if metadata && !native {
            check_metadata(&dir.join("metadata")).map_err(|e| format!("metadata: {e}"))?;
        }
        for (step, name) in &files {
            match step {
                Step::Table(db, _) if !files.contains_key(&Step::Database(db.clone())) => {
                    return Err(format!("{name} requires {db}-schema-create.sql"))
                }
                Step::Data(db, t, _)
                    if !files.contains_key(&Step::Table(db.clone(), t.clone())) =>
                {
                    return Err(format!("{name} requires {db}.{t}-schema.sql"))
                }
                _ => {}
            }
        }
        if native && files.values().any(|n| !sql_name(n).ends_with(NATIVE)) {
            return Err("mixed native and legacy dump".into());
        }
        Ok(Self {
            files,
            views,
            metadata,
            native,
            verified: None,
        })
    }

    pub fn verified_manifest(&self) -> Option<&[u8]> {
        self.verified.as_deref()
    }

    pub fn schemas(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.files.iter().map_while(|(step, name)| match step {
            Step::Database(_) => Some((name.as_str(), None)),
            Step::Table(db, _) => Some((name.as_str(), Some(db.as_str()))),
            Step::Data(..) => None,
        })
    }

    // BTreeMap iteration already orders each table's files by numeric chunk.
    pub fn tables(&self) -> Vec<(&str, Vec<&str>)> {
        let mut groups = BTreeMap::new();
        for (step, name) in &self.files {
            if let Step::Data(db, table, _) = step {
                groups
                    .entry((db.as_str(), table))
                    .or_insert_with(Vec::new)
                    .push(name.as_str());
            }
        }
        groups
            .into_iter()
            .map(|((db, _), files)| (db, files))
            .collect()
    }

    pub fn is_native(&self) -> bool {
        self.native
    }

    pub fn describe(&self) {
        if self.native {
            println!(
                "native v{} manifest and SHA-256 verified",
                if self.views {
                    3
                } else if self.metadata {
                    2
                } else {
                    1
                }
            );
        } else if self.metadata {
            println!("metadata present (completeness unverified)");
        }
        println!("{} SQL files", self.files.len());
        for (step, name) in &self.files {
            let stage = match step {
                Step::Database(_) => "database",
                Step::Table(_, _) => "table",
                Step::Data(..) => "data",
            };
            println!("{stage:8} {name}");
        }
    }
}

// Legacy metadata isn't a manifest. Check explicit signals without treating
// optional row counts, GTIDs or filenames as instructions for the restore.
fn check_metadata(path: &Path) -> io::Result<()> {
    use io::{BufRead, BufReader};
    let mut reader = BufReader::new(fs::File::open(path)?);
    if reader.fill_buf()?.is_empty() {
        return Err(io::Error::other("empty metadata"));
    }
    let mut started = false;
    let mut line = String::new();
    loop {
        line.clear();
        const LIMIT: u64 = 1024 * 1024;
        let size = reader.by_ref().take(LIMIT).read_line(&mut line)?;
        if size == 0 {
            break;
        }
        if size as u64 == LIMIT {
            return Err(io::Error::other("metadata line too long"));
        }
        let text = line.trim().trim_start_matches('#').trim_start();
        if text.starts_with("Started dump at:") {
            started = true;
        } else if text
            .strip_prefix("Finished dump at:")
            .is_some_and(|s| !s.trim().is_empty())
        {
            started = false;
        }
        if let Some((key, value)) = line.split_once('=') {
            if matches!(key.trim(), "is_view" | "is_sequence") && value.trim() != "0" {
                return Err(io::Error::other("unsupported view or sequence"));
            }
            if key.trim() == "local-infile" && value.trim() != "0" {
                return Err(io::Error::other("unsupported LOAD DATA"));
            }
        }
    }
    if started {
        return Err(io::Error::other("unfinished dump"));
    }
    Ok(())
}
