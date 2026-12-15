use super::{plan, Path, Target, VISIBLE};

pub(super) const FLAG: &str = "--restore-locked-exclusive";
pub(super) const HELP: &str =
    "Locked dump: DIRECTORY [--execute CONNECTION [--login-path NAME]] --restore-locked-exclusive
Execute trusted SQL only on an exclusive empty instance.";

pub(super) fn run(dir: &str, args: &[String]) -> Result<(), String> {
    let [args @ .., flag] = args else {
        return Err(HELP.into());
    };
    if dir.starts_with('-') || flag != FLAG {
        return Err(HELP.into());
    }
    let dir = Path::new(dir);
    let plan = plan::locked::scan(dir)?;
    plan.describe();
    if args.is_empty() {
        return Ok(());
    }
    let [execute, args @ ..] = args else {
        return Err(HELP.into());
    };
    if execute != "--execute" {
        return Err(HELP.into());
    }
    let (connection, rest) = plan::connection::Connection::parse(args)?;
    let login = match rest {
        [] => None,
        [flag, name] if flag == "--login-path" => Some(name.as_str()),
        _ => return Err(HELP.into()),
    };
    let target = Target {
        connection: connection.client(login)?,
        batch: false,
    };
    if target.query(VISIBLE)?.trim() != "1" {
        return Err("locked restore requires full visibility".into());
    }
    restore(&target, dir, &plan).map_err(|e| {
        format!("{e}. Discard the partial target. Nontransactional writes cannot roll back.")
    })
}

fn restore(target: &Target, dir: &Path, plan: &plan::Plan) -> Result<(), String> {
    target.check_empty()?;
    for (name, db) in plan.schemas() {
        target.send(dir, name, db, None, None)?;
    }
    for (db, files) in plan.tables() {
        for name in files {
            target.send(dir, name, Some(db), None, None)?;
        }
    }
    Ok(())
}
