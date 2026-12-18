//! A single connection policy for native sessions and Oracle mysql children.
use mysql::{ClientIdentity, OptsBuilder, SslOpts};
use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

// If built without our workspace patch, refuse to compile with public roots.
const _: () = assert!(webpki_roots::TLS_SERVER_ROOTS.is_empty());

const KEYS: &[&str] = &[
    "host", "port", "socket", "ssl-mode", "ssl-ca", "ssl-cert", "ssl-key",
];

enum Endpoint {
    Socket(String),
    Tcp {
        host: String,
        port: u16,
        tls: Option<Tls>,
    },
}
struct Tls {
    ca: String,
    identity: Option<(String, String)>,
}
pub struct Connection {
    endpoint: Endpoint,
    account: Option<(String, String)>,
}

type Options = BTreeMap<String, String>;

fn insert(opts: &mut Options, key: &str, value: &str) -> Result<(), String> {
    if value.len() > 1024
        || value.is_empty()
        || value.starts_with("--")
        || value.chars().any(char::is_control)
        || opts.insert(key.to_owned(), value.to_owned()).is_some()
    {
        return Err("duplicate or invalid connection option".into());
    }
    Ok(())
}

// Never pass the original file to mysql. Its parser supports includes, other
// groups and escapes that could change the endpoint or client behaviour.
fn read_file(path: &str, opts: &mut Options) -> Result<(), String> {
    let file = fs::File::open(path).map_err(|_| "cannot open defaults file")?;
    let meta = file.metadata().map_err(|_| "cannot stat defaults file")?;
    if !meta.is_file() || meta.len() > 65536 {
        return Err("invalid defaults file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err("defaults file must be private (chmod 600)".into());
        }
    }
    let content = std::io::read_to_string(file).map_err(|_| "cannot read defaults file")?;
    let mut lines = content
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    if lines.next() != Some("[client]") {
        return Err("expected [client] defaults".into());
    }
    for line in lines {
        let (k, v) = line
            .split_once('=')
            .ok_or("expected key=value in defaults")?;
        if !(KEYS.contains(&k) || matches!(k, "user" | "password"))
            || v.trim() != v
            || v.contains(['\\', '"', '\'', '#', ';'])
        {
            return Err("unsupported defaults option or syntax".into());
        }
        insert(opts, k, v)?;
    }
    Ok(())
}

fn path(value: String) -> Result<String, String> {
    if !Path::new(&value).is_absolute() {
        return Err("expected absolute socket or TLS path".into());
    }
    Ok(value)
}

impl Connection {
    // Consume the contiguous connection block where --port used to be.
    pub fn parse(mut args: &[String]) -> Result<(Self, &[String]), String> {
        let mut opts = Options::new();
        let mut defaults = None;
        while let [flag, tail @ ..] = args {
            let Some(k) = flag.strip_prefix("--") else {
                break;
            };
            let (k, value, rest) = match k.split_once('=') {
                Some((key, value)) => (key, value, tail),
                None if k == "defaults-file" || KEYS.contains(&k) => {
                    let [value, rest @ ..] = tail else {
                        return Err("missing connection option value".into());
                    };
                    (k, value.as_str(), rest)
                }
                None => break,
            };
            if k == "defaults-file" {
                if value.is_empty() || defaults.replace(value).is_some() || value.starts_with("--")
                {
                    return Err("invalid --defaults-file".into());
                }
            } else if KEYS.contains(&k) {
                insert(&mut opts, k, value)?;
            } else {
                break;
            }
            args = rest;
        }
        let account = if let Some(file) = defaults {
            read_file(file, &mut opts)?;
            Some((
                opts.remove("user").ok_or("defaults require user")?,
                opts.remove("password").ok_or("defaults require password")?,
            ))
        } else {
            None
        };
        let endpoint = if let Some(socket) = opts.remove("socket") {
            if !cfg!(unix) || !opts.is_empty() {
                return Err("socket requires Unix and excludes TCP and TLS options".into());
            }
            Endpoint::Socket(path(socket)?)
        } else {
            let port = opts
                .remove("port")
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|&p| p > 0)
                .ok_or("invalid port")?;
            let host = opts.remove("host").unwrap_or_else(|| "127.0.0.1".into());
            let final_label = host.rsplit('.').next().unwrap();
            if host.parse::<std::net::Ipv4Addr>().is_err()
                && (host.len() > 253
                    || !final_label.bytes().any(|c| c.is_ascii_alphabetic())
                    || final_label.to_ascii_lowercase().starts_with("0x")
                    || host.split('.').any(|s| {
                        s.is_empty()
                            || s.len() > 63
                            || s.starts_with('-')
                            || s.ends_with('-')
                            || !s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    }))
            {
                return Err("expected DNS name or IPv4 address".into());
            }
            let identity = match (opts.remove("ssl-cert"), opts.remove("ssl-key")) {
                (None, None) => None,
                (Some(c), Some(k)) => Some((path(c)?, path(k)?)),
                _ => return Err("provide both --ssl-cert and --ssl-key".into()),
            };
            let mode = opts.remove("ssl-mode");
            if mode
                .as_ref()
                .is_some_and(|m| !m.eq_ignore_ascii_case("VERIFY_IDENTITY"))
            {
                return Err("only --ssl-mode=VERIFY_IDENTITY is supported".into());
            }
            let tls = match opts.remove("ssl-ca") {
                Some(ca) => Some(Tls {
                    ca: path(ca)?,
                    identity,
                }),
                None if host == "127.0.0.1" && identity.is_none() && mode.is_none() => None,
                None => return Err("verified TCP requires --ssl-ca".into()),
            };
            Endpoint::Tcp { host, port, tls }
        };
        Ok((Self { endpoint, account }, args))
    }

    pub fn native(self, prefix: &str) -> Result<OptsBuilder, String> {
        let (user, password) = match self.account {
            Some(pair) => pair,
            None => {
                let get = |suffix: &str| {
                    let key = format!("{prefix}_{suffix}");
                    env::var(&key).map_err(|_| format!("missing {key}"))
                };
                (get("USER")?, get("PASSWORD")?)
            }
        };
        let opts = OptsBuilder::new()
            .prefer_socket(false)
            .user(Some(user))
            .pass(Some(password));
        Ok(match self.endpoint {
            Endpoint::Socket(s) => opts.socket(Some(s)),
            Endpoint::Tcp { host, port, tls } => {
                let ssl =
                    tls.map(|t| {
                        SslOpts::default()
                            .with_root_cert_path(Some(PathBuf::from(t.ca)))
                            .with_client_identity(t.identity.map(|(c, k)| {
                                ClientIdentity::new(PathBuf::from(c), PathBuf::from(k))
                            }))
                    });
                opts.ip_or_hostname(Some(host)).tcp_port(port).ssl_opts(ssl)
            }
        })
    }

    pub fn client(self, login: Option<&str>) -> Result<Client, String> {
        let auth = match (self.account, login) {
            (None, Some(name)) if crate::identifier(name) => Auth::Login(name.to_owned()),
            (Some((user, password)), None) => {
                let mut builder = tempfile::Builder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    builder.permissions(fs::Permissions::from_mode(0o700));
                }
                let dir = builder
                    .tempdir()
                    .map_err(|_| "cannot create private client directory")?;
                let mut file = tempfile::NamedTempFile::new_in(dir.path())
                    .map_err(|_| "cannot create private client file")?;
                writeln!(file, "[client]\nuser=\"{user}\"\npassword=\"{password}\"")
                    .map_err(|_| "cannot write client file")?;
                Auth::File(file, dir)
            }
            _ => return Err("use exactly one of --login-path or --defaults-file".into()),
        };
        Ok(Client {
            endpoint: self.endpoint,
            auth,
        })
    }
}

enum Auth {
    Login(String),
    File(tempfile::NamedTempFile, TempDir),
}
pub struct Client {
    endpoint: Endpoint,
    auth: Auth,
}
impl Client {
    pub fn command(&self) -> Command {
        let mut cmd = Command::new("mysql");
        cmd.env_remove("MYSQL_PWD")
            .env_remove("MYLOADER_PASSWORD")
            .env_remove("MYDUMPER_PASSWORD");
        match &self.auth {
            Auth::Login(name) => {
                cmd.arg("--no-defaults").arg(format!("--login-path={name}"));
            }
            Auth::File(file, dir) => {
                let mut arg = std::ffi::OsString::from("--defaults-file=");
                arg.push(file.path());
                cmd.arg(arg)
                    .env("MYSQL_TEST_LOGIN_FILE", dir.path().join("absent"));
            }
        }
        match &self.endpoint {
            Endpoint::Socket(s) => {
                cmd.arg("--protocol=SOCKET").arg(format!("--socket={s}"));
            }
            Endpoint::Tcp { host, port, tls } => {
                cmd.arg("--protocol=TCP")
                    .arg(format!("--host={host}"))
                    .arg(format!("--port={port}"));
                if let Some(t) = tls {
                    cmd.arg("--ssl-mode=VERIFY_IDENTITY")
                        .arg(format!("--ssl-ca={}", t.ca));
                    if let Some((cert, key)) = &t.identity {
                        cmd.arg(format!("--ssl-cert={cert}"))
                            .arg(format!("--ssl-key={key}"));
                    }
                }
            }
        }
        cmd
    }
}
