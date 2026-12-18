//! Dedicated file names keep legacy consumers out, even without a manifest.
use crate::{Plan, Step};
use std::{fs, io, path::Path};

pub const SUFFIX: &str = ".locked.native.sql";

fn inventory(dir: &Path, sealing: bool) -> Result<Plan, String> {
    let plan = Plan::inventory_mode(dir, sealing, true)?;
    if plan.metadata
        || !plan.native
        || plan
            .files
            .keys()
            .filter(|s| matches!(s, Step::Database(_)))
            .count()
            != 1
        || !plan.files.keys().any(|s| matches!(s, Step::Table(..)))
    {
        return Err("expected one locked database with tables and no position".into());
    }
    Ok(plan)
}

pub fn seal(dir: &Path, written: usize) -> io::Result<()> {
    inventory(dir, true)
        .map_err(io::Error::other)?
        .publish_inventory(dir, written, None, None)?;
    fs::remove_file(dir.join("dump.partial"))
}

pub fn scan(dir: &Path) -> Result<Plan, String> {
    let mut plan = inventory(dir, false)?;
    plan.verify_native(dir)?;
    plan.validate_streams(dir).map_err(|e| e.to_string())?;
    Ok(plan)
}
