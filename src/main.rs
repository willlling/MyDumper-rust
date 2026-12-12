mod plan;

use plan::Plan;
use std::{
    env,
    fs::File,
    io::{self, Read},
    path::Path,
    process::{Command, ExitCode, Stdio},
};

const HELP: &str =
    "Usage: myloader-rs DIRECTORY [--dry-run | --execute --port PORT --login-path NAME]
Default: validate filenames and print the plan offline.
Execute only trusted SQL on an empty, disposable MySQL 8 instance at 127.0.0.1.";

struct Target<'a> {
    port: u16,
    login: &'a str,
}

impl Target<'_> {
    fn client(&self) -> Command {
        let mut cmd = Command::new("mysql");
        cmd.arg("--no-defaults")
            .arg(format!("--login-path={}", self.login))
            .args(["--protocol=TCP", "--host=127.0.0.1"])
            .arg(format!("--port={}", self.port))
            .args([
                "--batch",
                "--skip-column-names",
                "--binary-mode",
                "--skip-reconnect",
                "--local-infile=0",
            ])
            .env_remove("MYSQL_PWD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    fn check_empty(&self) -> Result<(), String> {
        const QUERY: &str = "--execute=SELECT COUNT(*) FROM information_schema.schemata \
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
                "mysql preflight failed ({status}), check login and port"
            ));
        }
        if bytes != b"0\n" && bytes != b"0\r\n" {
            return Err("refusing restore: instance has visible user databases or unexpected preflight output".into());
        }
        Ok(())
    }

    fn restore(&self, dir: &Path, plan: &Plan) -> Result<(), String> {
        self.check_empty()?;
        for (name, db) in plan.entries() {
            let mut file = File::open(dir.join(name)).map_err(|e| format!("{name}: {e}"))?;
            let mut cmd = self.client();
            if let Some(db) = db {
                cmd.arg(format!("--database={db}"));
            }
            let mut child = cmd
                .stdin(Stdio::piped())
                .spawn()
                .map_err(|e| format!("{name}: cannot start mysql: {e}"))?;
            // Close stdin before waiting, even after a read or pipe error.
            let copied = io::copy(&mut file, &mut child.stdin.take().unwrap());
            let status = child.wait().map_err(|e| format!("{name}: {e}"))?;
            if !status.success() {
                return Err(format!("{name}: mysql failed ({status})"));
            }
            let count = copied.map_err(|e| format!("{name}: stream failed: {e}"))?;
            println!("sent {name} ({count} bytes)");
        }
        Ok(())
    }
}

fn run(args: &[String]) -> Result<(), String> {
    if matches!(args,[s] if s=="--help" || s=="-h") {
        println!("{HELP}");
        return Ok(());
    }
    let Some((dir, opts)) = args.split_first() else {
        return Err(HELP.into());
    };
    if dir.starts_with('-') {
        return Err(HELP.into());
    }
    let target = match opts {
        [] => None,
        [flag] if flag == "--dry-run" => None,
        [execute, p, port, l, login]
            if execute == "--execute"
                && p == "--port"
                && l == "--login-path"
                && plan::identifier(login) =>
        {
            Some(Target {
                port: port
                    .parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or("invalid TCP port")?,
                login,
            })
        }
        _ => return Err(HELP.into()),
    };
    let dir = Path::new(dir);
    let plan = Plan::scan(dir)?;
    if target.is_none() {
        println!("dry run (offline)");
    }
    plan.describe();
    if let Some(target) = target {
        target.restore(dir, &plan)?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(&env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
