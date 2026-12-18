//! One unpooled owner holds both the server and InnoDB locks for all reads.
use super::*;
use std::collections::BTreeMap;

pub(super) const HELP: &str =
    "Serial alternative after compression: --lock-tables-ddl-frozen SECONDS (1..60).
Freeze DDL and grants first. Blocks writes to all tables in DB.";

const MODE: &str =
    "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO,NO_ENGINE_SUBSTITUTION';";

pub(super) fn parse(args: &[String]) -> Result<(Option<Duration>, &[String])> {
    if let [flag, n] = args {
        if flag == "--lock-tables-ddl-frozen" {
            let seconds = n
                .parse()
                .ok()
                .filter(|n| (1..=60).contains(n))
                .ok_or(HELP)?;
            return Ok((Some(Duration::from_secs(seconds)), &[]));
        }
    }
    Ok((None, args))
}

type Tables = BTreeMap<String, String>;

fn inventory(c: &mut Conn, db: &str) -> Result<Tables> {
    let rows: Vec<(String, String, Option<String>)> = source(c.exec(
        "SELECT table_name,table_type,engine FROM information_schema.tables
         WHERE BINARY table_schema=? LIMIT 100000",
        (db,),
    ))?;
    if rows.is_empty() || rows.len() >= MAX_FILES {
        return Err("invalid locked table count".into());
    }
    let mut tables = Tables::new();
    for (name, kind, engine) in rows {
        if !identifier(&name)
            || kind != "BASE TABLE"
            || !matches!(engine.as_deref(), Some("InnoDB" | "MyISAM" | "MEMORY"))
        {
            return Err("unsupported locked object".into());
        }
        tables.insert(name, engine.unwrap());
    }
    Ok(tables)
}

fn verify(c: &mut Conn, db: &str, tables: &Tables) -> Result<()> {
    if inventory(c, db)? != *tables {
        return Err("locked inventory changed".into());
    }
    // Require positive evidence, including internal InnoDB locks that drain
    // pre-existing writers. A READ LOCAL lock would also fail the MDL check.
    let mdl: Vec<(String, String)> = source(c.query(
        "SELECT object_schema,object_name FROM performance_schema.metadata_locks
         WHERE owner_thread_id=PS_CURRENT_THREAD_ID() AND object_type='TABLE'
         AND lock_type='SHARED_READ_ONLY' AND lock_status='GRANTED'
         ORDER BY BINARY object_schema,BINARY object_name",
    ))?;
    let innodb: Vec<String> = source(c.exec(
        "SELECT object_name FROM performance_schema.data_locks
         WHERE thread_id=PS_CURRENT_THREAD_ID() AND engine='INNODB'
         AND lock_type='TABLE' AND lock_mode='S' AND lock_status='GRANTED'
         AND BINARY object_schema=? ORDER BY BINARY object_name",
        (db,),
    ))?;
    if !mdl
        .iter()
        .map(|(d, t)| (d.as_str(), t))
        .eq(tables.keys().map(|t| (db, t)))
        || !innodb.iter().eq(tables
            .iter()
            .filter(|(_, e)| *e == "InnoDB")
            .map(|(t, _)| t))
    {
        return Err("missing strict table locks".into());
    }
    Ok(())
}

impl Dump<'_> {
    pub(super) fn create_locked(&self, stem: impl AsRef<str>) -> Result<BufWriter<Stream<File>>> {
        let stem = stem.as_ref();
        let name = format!(
            "{}{stem}{}{}",
            self.db,
            myloader_rs::locked::SUFFIX,
            self.compression.suffix()
        );
        let mut out = self
            .compression
            .writer(File::create_new(self.dir.join(name))?)?;
        writeln!(out, "{MODE}")?;
        Ok(out)
    }

    pub(super) fn export_locked(&self, opts: OptsBuilder, budget: Duration) -> Result<()> {
        let opts = bounded(opts, Duration::from_secs(5));
        let mut owner = source(Conn::new(opts.clone()))?;
        let mut timer = source(Conn::new(opts))?;
        source(timer.query_drop("SET SESSION wait_timeout=90"))?;
        self.snapshot.prepare(&mut owner, self.db)?;
        Self::prepare(&mut owner)?;
        source(owner.query_drop("SET SESSION lock_wait_timeout=3, innodb_lock_wait_timeout=3, wait_timeout=65, net_write_timeout=5"))?;
        if source(owner.query_first::<u8, _>(myloader_rs::foreign::VISIBLE))? != Some(1) {
            return Err("locked export requires full visibility".into());
        }
        self.check_objects(&mut owner)?;
        let db = self.db;
        let inbound: Option<u8> = source(owner.exec_first(
            "SELECT EXISTS(SELECT 1 FROM information_schema.key_column_usage
                           WHERE BINARY referenced_table_schema=?)",
            (db,),
        ))?;
        if inbound != Some(0) {
            return Err("incoming foreign keys unsupported".into());
        }
        let tables = inventory(&mut owner, db)?;
        let list = tables
            .keys()
            .map(|t| format!("`{db}`.`{t}` READ"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("LOCK TABLES {list}");
        // The watchdog may only disconnect this dedicated owner. Verify
        // routing before acquiring table locks and again on timeout.
        let id = owner.connection_id();
        let token: String =
            source(owner.query_first("SELECT HEX(RANDOM_BYTES(24))"))?.ok_or("no owner token")?;
        if source(owner.exec_first::<u8, _, _>("SELECT GET_LOCK(?,0)", (&token,)))? != Some(1)
            || !owns(&mut timer, &token, id)
        {
            return Err("cannot verify watchdog routing".into());
        }
        source(owner.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"))?;
        source(owner.query_drop("SET autocommit=0, innodb_table_locks=1"))?;
        let (done, signal) = mpsc::channel();
        let counts = thread::scope(|scope| -> Result<Vec<usize>> {
            let deadline = Instant::now() + budget;
            let watchdog = scope.spawn(move || {
                if signal
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .is_err()
                {
                    if owns(&mut timer, &token, id) {
                        let _ = timer.query_drop(format!("KILL CONNECTION {id}"));
                    }
                    return false;
                }
                true
            });
            let result = (|| -> Result<Vec<usize>> {
                source(owner.query_drop(sql))?;
                verify(&mut owner, db, &tables)?;
                self.database_schema(&mut owner)?;
                let mut counts = Vec::new();
                for (t, engine) in &tables {
                    let table = self.describe(&mut owner, t)?;
                    let suffix = if engine == "InnoDB" { " FOR SHARE" } else { "" };
                    counts.push(self.stream(&mut owner, t, &table, suffix, 0)?);
                }
                verify(&mut owner, db, &tables)?;
                Ok(counts)
            })();
            let unlock = source(owner.query_drop("UNLOCK TABLES"));
            let _ = done.send(());
            if !watchdog.join().map_err(|_| "lock watchdog failed")? || Instant::now() >= deadline {
                return Err("locked export timed out".into());
            }
            unlock?;
            result
        })?;
        drop(owner);
        for (t, n) in tables.keys().zip(counts) {
            println!("{t}: {n} rows");
        }
        myloader_rs::locked::seal(self.dir, self.written.load(Ordering::Relaxed))?;
        Ok(())
    }
}

fn owns(timer: &mut Conn, token: &str, id: u32) -> bool {
    let owner = timer.exec_first::<Option<u32>, _, _>("SELECT IS_USED_LOCK(?)", (token,));
    matches!(owner, Ok(Some(Some(actual))) if actual == id)
}
