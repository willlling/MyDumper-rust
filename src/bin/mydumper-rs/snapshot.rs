use super::{source, Conn, Queryable, Result};

pub(super) const HELP: &str = "Single reader: append [--no-locks | --backup-lock] after optional compression instead of parallel options.
  --no-locks     Use one consistent snapshot without a global read or instance lock.
  --backup-lock  Hold LOCK INSTANCE FOR BACKUP during that snapshot (requires BACKUP_ADMIN).
Both allow concurrent DML. Pause DDL and grant changes. See docs/snapshot.md for required grants.
For serial row triggers append --triggers immediately after --rows-per-file N.";

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Snapshot {
    Default,
    NoLocks,
    BackupLock,
}

impl Snapshot {
    pub(super) fn parse(args: &[String]) -> (&[String], Self) {
        let Some((flag, prefix)) = args.split_last() else {
            return (args, Self::Default);
        };
        // Only recognize a suffix after a row limit or compression value.
        if !matches!(prefix, [.., key, _] if key == "--rows-per-file" || key == "--compress") {
            return (args, Self::Default);
        }
        let mode = match flag.as_str() {
            "--no-locks" => Self::NoLocks,
            "--backup-lock" => Self::BackupLock,
            _ => return (args, Self::Default),
        };
        (prefix, mode)
    }

    pub(super) fn prepare(self, c: &mut Conn, db: &str) -> Result<()> {
        let version: String =
            source(c.query_first("SELECT VERSION()"))?.ok_or("missing version")?;
        if !version.starts_with("8.") {
            return Err("requires MySQL 8".into());
        }
        // Preserve the original policy for implicit serial and FTWRL exports.
        if self == Self::Default {
            let grants: Option<u64> = source(c.query_first(
                "SELECT COUNT(DISTINCT privilege_type)
                 FROM information_schema.user_privileges
                 WHERE BINARY grantee=CONCAT(CHAR(39),
                   REPLACE(CURRENT_USER(),'@',CONCAT(CHAR(39),'@',CHAR(39))),CHAR(39))
                 AND @@partial_revokes=0
                 AND privilege_type IN ('SELECT','TRIGGER','EVENT')",
            ))?;
            if grants != Some(3) {
                return Err("requires direct global SELECT, TRIGGER and EVENT privileges without partial revokes".into());
            }
            return Ok(());
        }
        check_access(c, db)?;
        source(c.query_drop("SET SESSION lock_wait_timeout=3"))?;
        if self == Self::BackupLock {
            c.query_drop("LOCK INSTANCE FOR BACKUP")
                .map_err(|_| "backup lock failed (check BACKUP_ADMIN and conflicting DDL)")?;
        }
        Ok(())
    }

    // This is a dedicated, unpooled reader. On any earlier error its
    // disconnect releases both the transaction and any instance lock.
    pub(super) fn release(self, c: &mut Conn) -> Result<()> {
        if self == Self::BackupLock {
            source(c.query_drop("UNLOCK INSTANCE"))?;
        }
        Ok(())
    }
}

fn check_access(c: &mut Conn, db: &str) -> Result<()> {
    // Require positive evidence of direct grants, independent of which
    // objects happen to be visible. Reject ambiguous account spellings.
    let privileges: Vec<(String, u8)> = source(c.exec(
        "SELECT privilege_type, global_scope FROM (
             SELECT privilege_type, grantee, 1 AS global_scope
             FROM information_schema.user_privileges
             UNION ALL
             SELECT privilege_type, grantee, 0
             FROM information_schema.schema_privileges
             WHERE BINARY table_schema=? OR
                 (@@partial_revokes=0 AND BINARY table_schema=REPLACE(?, '_', CONCAT(CHAR(92),'_')))
         ) AS direct_grants
         WHERE LENGTH(CURRENT_USER())-LENGTH(REPLACE(CURRENT_USER(),'@',''))=1
           AND BINARY grantee=CONCAT(CHAR(39),
               REPLACE(CURRENT_USER(),'@',CONCAT(CHAR(39),'@',CHAR(39))),CHAR(39))",
        (db, db),
    ))?;
    for name in ["SELECT", "TRIGGER", "EVENT"] {
        if !privileges.iter().any(|(p, _)| p == name) {
            return Err(format!("requires direct {name} privilege on the entire database").into());
        }
    }
    // SHOW_ROUTINE is dynamic and absent from USER_PRIVILEGES. Inspect
    // only the privilege list of a global grant, never print grant text.
    let grants: Vec<String> = source(c.query("SHOW GRANTS"))?;
    if grants.iter().any(|g| g.starts_with("REVOKE ")) {
        return Err("partial revokes are unsupported".into());
    }
    if !privileges
        .iter()
        .any(|(p, scope)| p == "SELECT" && *scope == 1)
        && !grants.iter().any(|g| {
            g.strip_prefix("GRANT ")
                .and_then(|s| s.split_once(" ON *.* TO "))
                .is_some_and(|(list, _)| list.split(',').any(|p| p.trim() == "SHOW_ROUTINE"))
        })
    {
        return Err(
            "requires direct global SHOW_ROUTINE or global SELECT for routine visibility".into(),
        );
    }
    Ok(())
}
