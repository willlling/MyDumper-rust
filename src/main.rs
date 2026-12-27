use myloader_rs as plan;
mod resume;

use plan::{
    compression::input,
    foreign::{ForeignKeys, VISIBLE},
    Plan,
};
use std::{
    env,
    io::{self, Read},
    path::Path,
    process::{Command, ExitCode, Stdio},
    sync::Mutex,
    thread,
};

mod batch;
mod locked;

const HELP: &str =
    "Usage: myloader-rs DIRECTORY [--dry-run | --execute CONNECTION [--login-path NAME] [--batch-native]] [--threads 1..32]
Default: validate files and compression and print the plan offline.
Execute only trusted SQL on an empty, disposable MySQL 8 instance.
CONNECTION: [--defaults-file FILE] [--socket PATH | --port PORT [--host HOST] [[--ssl-mode=VERIFY_IDENTITY] --ssl-ca CA [--ssl-cert CERT --ssl-key KEY]]].";

struct Target {
    connection: plan::connection::Client,
    batch: bool,
}

impl Target {
    fn client(&self) -> Command {
        let mut cmd = self.connection.command();
        cmd.args([
            "--batch",
            "--default-character-set=utf8mb4",
            "--skip-column-names",
            "--binary-mode",
            "--skip-reconnect",
            "--local-infile=0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        cmd
    }

    fn check_empty(&self) -> Result<(), String> {
        const QUERY: &str = "--execute=SELECT COUNT(*) /*!80030 + @@SESSION.sql_generate_invisible_primary_key */ FROM information_schema.schemata \
            WHERE schema_name NOT IN ('mysql','sys','information_schema','performance_schema')";
        let mut child = self
            .client()
            .arg(QUERY)
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start mysql: {e}"))?;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()
            .unwrap()
            .take(32)
            .read_to_end(&mut bytes);
        let status = child.wait().map_err(|e| e.to_string())?;
        if read.is_err() || !status.success() {
            return Err(format!(
                "mysql preflight failed ({status}), check connection settings"
            ));
        }
        if bytes != b"0\n" && bytes != b"0\r\n" {
            return Err("refusing restore: instance has visible user databases or automatic invisible keys enabled or unexpected preflight output".into());
        }
        Ok(())
    }

    fn query(&self, sql: &str) -> Result<String, String> {
        let output = self
            .client()
            .arg("--execute")
            .arg(sql)
            .stdout(Stdio::piped())
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err("catalog or DDL operation failed".into());
        }
        String::from_utf8(output.stdout).map_err(|_| "invalid catalog output".into())
    }

    fn restore(
        &self,
        dir: &Path,
        plan: &Plan,
        threads: usize,
        foreign: Option<&ForeignKeys>,
        views: Option<&plan::views::Views>,
    ) -> Result<(), String> {
        if self.batch && !plan.is_native() {
            return Err("--batch-native requires a native dump".into());
        }
        let schemas = if self.batch {
            batch::preflight(dir, plan, false)?
        } else {
            Default::default()
        };
        // A restricted catalog could hide a conflict in a later database
        // until earlier CREATEs have already committed.
        if plan.is_native()
            && plan
                .schemas()
                .filter(|(_, db)| db.is_none())
                .nth(1)
                .is_some()
        {
            const ACCESS: &str = "SELECT IF(VERSION() LIKE '8.%' AND @@partial_revokes=0
                AND @@lower_case_table_names<>1
                AND LENGTH(CURRENT_USER())-LENGTH(REPLACE(CURRENT_USER(),'@',''))=1
                AND COUNT(DISTINCT privilege_type)=3,1,0)
                FROM information_schema.user_privileges
                WHERE BINARY grantee=CONCAT(CHAR(39),REPLACE(CURRENT_USER(),'@',CONCAT(CHAR(39),'@',CHAR(39))),CHAR(39))
                AND privilege_type IN ('SELECT','CREATE','INSERT')";
            if self.query(ACCESS)?.trim() != "1" {
                return Err("multi-database restore requires MySQL 8, case-preserving names and direct global SELECT, CREATE and INSERT without partial revokes".into());
            }
        }
        self.check_empty()?;
        if foreign.is_some() && self.query(VISIBLE)?.trim() != "1" {
            return Err("insufficient foreign key catalog visibility or unsupported target".into());
        }
        if let Some(views) = views {
            views.preflight(|sql| self.query(sql))?;
        }
        for (name, db) in plan.schemas() {
            self.send(
                dir,
                name,
                db,
                None,
                foreign
                    .and_then(|k| k.schemas.get(name))
                    .map(String::as_str),
            )?;
        }
        load_tables(plan.tables(), threads, |db, name| {
            let batch = self
                .batch
                .then(|| batch::Batch::check(self, db, name, dir, &schemas))
                .transpose()?;
            self.send(dir, name, Some(db), batch, None)
        })?;
        if let Some(keys) = foreign {
            for sql in keys.alters() {
                self.query(&sql).map_err(|_| "foreign key ALTER failed")?;
            }
            keys.verify(self.query(&keys.query())?.lines())?;
            println!("foreign keys verified");
        }
        if let Some(views) = views {
            views.restore(|sql| self.query(sql))?;
        }
        Ok(())
    }

    fn send(
        &self,
        dir: &Path,
        name: &str,
        db: Option<&str>,
        batch: Option<batch::Batch>,
        schema: Option<&str>,
    ) -> Result<(), String> {
        let mut file: Box<dyn Read + '_> = match schema {
            Some(sql) => Box::new(sql.as_bytes()),
            None => input(&dir.join(name)).map_err(|e| format!("{name}: {e}"))?,
        };
        let mut cmd = self.client();
        if let Some(db) = db {
            cmd.arg(format!("--database={db}"));
        }
        if batch.is_some() {
            cmd.arg(format!("--max-allowed-packet={}", batch::MAX_LINE));
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{name}: cannot start mysql: {e}"))?;
        // Close stdin before waiting, even after a read or pipe error.
        let mut stdin = child.stdin.take().unwrap();
        let copied = match batch {
            Some(batch) => batch.copy(file, &mut stdin),
            None => io::copy(&mut file, &mut stdin),
        };
        drop(stdin);
        let status = child.wait().map_err(|e| format!("{name}: {e}"))?;
        if !status.success() {
            return Err(format!("{name}: mysql failed ({status})"));
        }
        let count = copied.map_err(|e| format!("{name}: stream failed: {e}"))?;
        if count == 0 {
            return Err(format!("{name}: empty SQL stream"));
        }
        println!("sent {name} ({count} bytes)");
        Ok(())
    }
}

fn load_tables(
    tables: Vec<(&str, Vec<&str>)>,
    threads: usize,
    send: impl Fn(&str, &str) -> Result<(), String> + Sync,
) -> Result<(), String> {
    let workers = threads.min(tables.len());
    let pending = Mutex::new(tables.into_iter());
    let failure = std::sync::OnceLock::new();
    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let Some((db, files)) = pending.lock().unwrap().next() else {
                    return;
                };
                for name in files {
                    if failure.get().is_some() {
                        return;
                    }
                    if let Err(e) = send(db, name) {
                        failure.get_or_init(|| e);
                        return;
                    }
                }
            });
        }
    });
    failure.into_inner().map_or(Ok(()), Err)
}

fn help() -> String {
    format!("{HELP}\n\nNative InnoDB restore on an exclusive target with --defaults-file or MYLOADER_USER and MYLOADER_PASSWORD:\n\
    myloader-rs DIRECTORY --execute CONNECTION (--resumable | --resume) RECEIPT\n\
    Start on an empty instance with --resumable. Keep the receipt outside the dump.\n\
    --resume verifies committed rows before appending or reporting completion.\n\
    For staged native restore or dry-run append --foreign-keys or --views (includes foreign keys) before optional --threads.")
}

fn strip_mode(opts: &[String], foreign: bool) -> Result<&[String], String> {
    match opts {
        [rest @ .., flag] if flag == "--foreign-keys" || flag == "--views" => Ok(rest),
        _ if foreign => Err("expected --foreign-keys or --views before optional --threads".into()),
        _ => Ok(opts),
    }
}

fn run(args: &[String]) -> Result<(), String> {
    // Give the strict append parser the entire command before any other mode consumes flags.
    if args.iter().any(|s| s == "--append-native") {
        return resume::append::run(args);
    }
    if matches!(args,[s] if s=="--help" || s=="-h") {
        println!("{}", help());
        println!("Serial staged backups require DIRECTORY [--dry-run | --execute CONNECTION] --triggers or --objects.");
        return Ok(());
    }
    let views = args.iter().any(|s| s == "--views");
    if views
        && args.iter().any(|s| {
            matches!(
                s.as_str(),
                "-B" | "--target-database"
                    | "--foreign-keys"
                    | "--batch-native"
                    | "--resume"
                    | "--resumable"
            )
        })
    {
        return Err("--views cannot use remap, explicit foreign keys, batch or resume".into());
    }
    if args
        .iter()
        .any(|s| matches!(s.as_str(), "-B" | "--target-database"))
    {
        return resume::remap::run(args);
    }
    if args.iter().any(|s| s == "--triggers" || s == "--objects") {
        return resume::triggers::run(args);
    }
    let Some((dir, opts)) = args.split_first() else {
        return Err(help());
    };
    let foreign = views || opts.iter().any(|arg| arg == "--foreign-keys");
    if foreign
        && opts
            .iter()
            .any(|arg| matches!(arg.as_str(), "--batch-native" | "--resume" | "--resumable"))
    {
        return Err("--foreign-keys cannot use batch or resume".into());
    }
    if opts.iter().any(|arg| arg == locked::FLAG) {
        return locked::run(dir, opts);
    }
    if dir.starts_with('-') {
        return Err(help());
    }
    if opts.iter().any(|arg| arg == "--replace-tables") {
        return resume::swap::run(args);
    }
    let (connection, opts) = match opts {
        [execute, rest @ ..] if execute == "--execute" => {
            let (connection, rest) = plan::connection::Connection::parse(rest)?;
            if let [mode, receipt] = rest {
                if matches!(mode.as_str(), "--resumable" | "--resume") {
                    return resume::restore(
                        Path::new(dir),
                        connection,
                        Path::new(receipt),
                        mode == "--resume",
                    );
                }
            }
            (Some(connection), rest)
        }
        _ => (None, opts),
    };
    let (opts, threads) = match opts {
        [rest @ .., flag, n] if flag == "--threads" => (
            strip_mode(rest, foreign)?,
            n.parse::<usize>()
                .ok()
                .filter(|v| (1..=32).contains(v))
                .ok_or("--threads must be 1..32")?,
        ),
        _ => (strip_mode(opts, foreign)?, 1),
    };
    let target = match connection {
        None if opts.is_empty() || matches!(opts,[s] if s=="--dry-run") => None,
        None => return Err(help()),
        Some(connection) => {
            let (login, extra) = match opts {
                [flag, name, rest @ ..] if flag == "--login-path" => (Some(name.as_str()), rest),
                _ => (None, opts),
            };
            if !(extra.is_empty() || matches!(extra,[s] if s=="--batch-native")) {
                return Err(help());
            }
            Some(Target {
                connection: connection.client(login)?,
                batch: !extra.is_empty(),
            })
        }
    };
    let dir = Path::new(dir);
    let (plan, keys, views) = if views {
        let (plan, keys, views) = Plan::scan_views(dir)?;
        (plan, Some(keys), Some(views))
    } else if foreign {
        let (p, k) = Plan::scan_foreign(dir)?;
        println!("{} deferred foreign keys", k.alters().count());
        (p, Some(k), None)
    } else {
        (Plan::scan(dir)?, None, None)
    };
    if plan.is_native() && !target.as_ref().is_some_and(|target| target.batch) {
        batch::preflight(dir, &plan, true)?;
    }
    if target.is_none() {
        println!("dry run (offline)");
    }
    plan.describe();
    if let Some(v) = &views {
        v.describe();
    }
    if let Some(target) = target {
        target
            .restore(dir, &plan, threads, keys.as_ref(), views.as_ref())
            .map_err(|e| {
                if foreign {
                    format!("{e}. Discard any partial target before retrying")
                } else {
                    e
                }
            })?;
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    if matches!(args.as_slice(), [s] if s == "--help" || s == "-h") {
        println!("{}", locked::HELP);
    }
    match run(&args) {
        Ok(()) => {
            if matches!(args.as_slice(), [s] if s == "--help" || s == "-h") {
                println!("{}", resume::remap::HELP);
                println!("{}", resume::append::HELP);
                println!("\nOptional for trusted native InnoDB dumps on an exclusive target:\n\
                    myloader-rs DIRECTORY --execute --port PORT --login-path NAME --batch-native [--threads 1..32]\n\
                    Each batch commits independently. Discard the target on failure. No resume.");
                println!("{}", resume::swap::HELP);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Barrier,
    };

    #[test]
    fn two_workers_overlap_and_join_after_failure() {
        let active = AtomicUsize::new(0);
        let starts = AtomicUsize::new(0);
        let gate = Barrier::new(2);
        let tables = vec![
            ("db", vec!["a1", "a2"]),
            ("db", vec!["b1"]),
            ("db", vec!["c1"]),
        ];
        let result = load_tables(tables, 2, |_, name| {
            assert!(matches!(name, "a1" | "b1"));
            starts.fetch_add(1, SeqCst);
            assert!(active.fetch_add(1, SeqCst) < 2);
            gate.wait();
            active.fetch_sub(1, SeqCst);
            Err(name.to_owned())
        });
        assert!(result.is_err());
        assert_eq!(starts.load(SeqCst), 2);
        assert_eq!(active.load(SeqCst), 0);
    }
}
