use myloader_rs::{database, Plan, MAX_FILES};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
    process::ExitCode,
};

const MANIFEST: &str = "mydumper-rs.manifest";
const TARGET: &str = "target.manifest";
const SEAL: &str = "delta.complete";
const PARTIAL: &str = "dump.partial";
const USAGE: &str = "Usage: mydumper-delta pack BASE NEXT NEW_DELTA\n       mydumper-delta materialize BASE DELTA NEW_SNAPSHOT";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Names = BTreeSet<String>;

fn inventory(dir: &Path) -> Result<Names> {
    // A trailing slash otherwise makes lstat follow a directory symlink.
    let root = dir.components().collect::<std::path::PathBuf>();
    if !root.symlink_metadata()?.is_dir() {
        return Err("expected a real directory".into());
    }
    let mut names = Names::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if !meta.is_file() || names.len() >= MAX_FILES + 3 {
            return Err("unexpected entry or too many files".into());
        }
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
            return Err("hard-linked input".into());
        }
        names.insert(
            entry
                .file_name()
                .into_string()
                .map_err(|_| "invalid filename")?,
        );
    }
    Ok(names)
}

fn read(dir: &Path, name: &str, limit: u64) -> Result<String> {
    let mut data = String::new();
    File::open(dir.join(name))?
        .take(limit + 1)
        .read_to_string(&mut data)?;
    if data.len() as u64 > limit {
        return Err("oversized metadata".into());
    }
    Ok(data)
}

#[derive(PartialEq)]
struct Entry<'a> {
    hash: &'a str,
    size: u64,
}

struct Index<'a> {
    db: &'a str,
    files: BTreeMap<&'a str, Entry<'a>>,
}

// Delta metadata is untrusted. Only open flat ASCII SQL names, and require
// the shared native validator to reproduce the exact manifest before publish.
fn index(data: &str) -> Result<Index<'_>> {
    let mut lines = data.lines();
    let metadata = match lines.next() {
        Some("mydumper-rs v1 sha256") => false,
        Some("mydumper-rs v2 sha256") => true,
        _ => return Err("expected native manifest".into()),
    };
    let mut files = BTreeMap::new();
    let mut db = None;
    let end = lines.next_back().ok_or("missing footer")?;
    for line in lines {
        let mut fields = line.split(' ');
        let hash = fields.next().unwrap();
        let size = fields.next().ok_or("missing size")?.parse::<u64>()?;
        let name = fields.next().ok_or("missing filename")?;
        let sql = name
            .strip_suffix(".gz")
            .or_else(|| name.strip_suffix(".zst"))
            .unwrap_or(name);
        if fields.next().is_some()
            || hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || size == 0
            || !(sql.ends_with(".native.sql")
                || (metadata && name == "metadata" && size <= 1_048_576 && files.is_empty()))
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            || files.len() >= MAX_FILES + usize::from(metadata)
            || files.insert(name, Entry { hash, size }).is_some()
        {
            return Err("invalid native entry".into());
        }
        if let Some(id) = sql.strip_suffix("-schema-create.native.sql") {
            if !database(id) || db.replace(id).is_some() {
                return Err("expected one database".into());
            }
        }
    }
    if metadata != files.contains_key("metadata") || end != format!("complete {}", files.len()) {
        return Err("invalid manifest footer".into());
    }
    Ok(Index {
        db: db.ok_or("missing database")?,
        files,
    })
}

fn snapshot(dir: &Path) -> Result<String> {
    if !inventory(dir)?.contains(MANIFEST) {
        return Err("missing native manifest".into());
    }
    Plan::scan(dir)?;
    read(dir, MANIFEST, MAX_FILES as u64 * 320)
}

fn write(dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    let mut f = File::create_new(dir.join(name))?;
    f.write_all(data)?;
    f.sync_all()
}

fn copy(src: &Path, out: &Path, name: &str, entry: &Entry, pack: bool) -> Result<()> {
    let mut input = File::open(src.join(name))?;
    let path = out.join(name);
    let mut dest = File::create_new(&path)?;
    if input.metadata()?.len() != entry.size || io::copy(&mut input, &mut dest)? != entry.size {
        return Err(format!("length mismatch: {name}").into());
    }
    dest.sync_all()?;
    // Materialization checks every output byte when generating the manifest.
    if pack {
        let mut hash = Sha256::new();
        io::copy(&mut File::open(path)?, &mut hash)?;
        if hex::encode(hash.finalize()) != entry.hash {
            return Err(format!("SHA-256 mismatch: {name}").into());
        }
    }
    Ok(())
}

fn run(pack: bool, base: &Path, second: &Path, out: &Path) -> Result<()> {
    let base_text = snapshot(base)?;
    let mut payload = Names::new();
    let target_text = if pack {
        snapshot(second)?
    } else {
        payload = inventory(second)?;
        if !payload.remove(SEAL) || !payload.remove(TARGET) {
            return Err("missing delta metadata".into());
        }
        read(second, TARGET, MAX_FILES as u64 * 320)?
    };
    let seal = format!(
        "mydumper-delta v1 sha256\nbase {:x}\ntarget {:x}\n",
        Sha256::digest(&base_text),
        Sha256::digest(&target_text)
    );
    if !pack && read(second, SEAL, 256)? != seal {
        return Err("wrong base or damaged delta metadata".into());
    }
    let old = index(&base_text)?;
    let new = index(&target_text)?;
    if old.db != new.db {
        return Err("database mismatch".into());
    }
    let changed = |name: &str| old.files.get(name) != new.files.get(name);
    if !pack
        && !payload.iter().map(String::as_str).eq(new
            .files
            .keys()
            .copied()
            .filter(|name| changed(name)))
    {
        return Err("unexpected or missing delta files".into());
    }

    let parent = out.parent().ok_or("invalid output")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    }
    .canonicalize()?;
    if parent.starts_with(base.canonicalize()?) || parent.starts_with(second.canonicalize()?) {
        return Err("output inside input".into());
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(out)?;
    write(out, PARTIAL, b"pending\n")?;
    let dir = File::open(out)?;
    dir.sync_all()?;
    File::open(parent)?.sync_all()?;

    let (mut reused, mut written) = (0u128, 0u128);
    for (&name, entry) in &new.files {
        let source = if changed(name) {
            second
        } else {
            reused += u128::from(entry.size);
            if pack {
                continue;
            }
            base
        };
        copy(source, out, name, entry, pack)?;
        written += u128::from(entry.size);
    }
    if pack {
        write(out, TARGET, target_text.as_bytes())?;
        write(out, SEAL, seal.as_bytes())?;
    } else {
        Plan::write_pending_manifest(
            out,
            new.files.len() - usize::from(new.files.contains_key("metadata")),
            Some(target_text.as_bytes()),
        )?;
    }
    dir.sync_all()?;
    fs::remove_file(out.join(PARTIAL))?;
    if let Err(e) = dir.sync_all() {
        write(out, PARTIAL, b"sync failed\n")?;
        return Err(e.into());
    }
    println!("reused_sql_bytes={reused} written_sql_bytes={written}");
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        [mode, base, second, out] if mode == "pack" || mode == "materialize" => run(
            mode == "pack",
            Path::new(base),
            Path::new(second),
            Path::new(out),
        ),
        _ => Err(USAGE.into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mydumper-delta: {e}");
            ExitCode::FAILURE
        }
    }
}
