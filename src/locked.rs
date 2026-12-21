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
    check_writes(&target, &plan)?;
    target.check_empty()?;
    restore(&target, dir, &plan).map_err(|e| {
        format!("{e}. Discard the partial target. Nontransactional writes cannot roll back.")
    })
}

// The locked inventory contains exactly one database and at least one table.
// Take its validated ASCII identifier from the plan, never from SQL text.
fn check_writes(target: &Target, plan: &plan::Plan) -> Result<(), String> {
    let db = plan
        .schemas()
        .find_map(|(_, db)| db)
        .ok_or("missing locked database")?;
    let data = !plan.tables().is_empty();
    // Direct grants only, as in VISIBLE. Do not combine privileges from
    // overlapping database patterns: MySQL may use just one matching row.
    let query = format!(
        "WITH account_grants AS (
            SELECT CONCAT(CHAR(39), REPLACE(CURRENT_USER(),'@',
                   CONCAT(CHAR(39),'@',CHAR(39))), CHAR(39)) AS principal
         ), matching AS (
            SELECT table_schema, privilege_type
            FROM information_schema.schema_privileges, account_grants
            WHERE BINARY grantee = principal
              AND BINARY '{db}' LIKE BINARY table_schema ESCAPE 0x5C
         ), direct_writes AS (
            SELECT privilege_type FROM information_schema.user_privileges, account_grants
            WHERE BINARY grantee = principal
            UNION ALL
            SELECT privilege_type FROM matching
            WHERE (SELECT COUNT(DISTINCT BINARY table_schema) FROM matching) = 1
              AND BINARY table_schema IN ('{db}', REPLACE('{db}','_',CONCAT(CHAR(92),'_')))
         )
         SELECT COUNT(DISTINCT privilege_type) FROM direct_writes
         WHERE privilege_type IN ({})",
        if data {
            "'CREATE','INSERT'"
        } else {
            "'CREATE'"
        }
    );
    let expected = if data { "2" } else { "1" };
    let result = target
        .query(&query)
        .map_err(|_| "cannot verify locked restore privileges")?;
    if result.trim() != expected {
        return Err(
            "locked restore requires direct CREATE and, for data, INSERT on the target database"
                .into(),
        );
    }
    Ok(())
}

fn restore(target: &Target, dir: &Path, plan: &plan::Plan) -> Result<(), String> {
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
