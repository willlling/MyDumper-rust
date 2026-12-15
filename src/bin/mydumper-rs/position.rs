use super::{source, Conn, Queryable, Result, HELP};
use mysql::Row;

pub(super) enum Capture {
    Local,
    Replica,
}

// Row and conversion errors can contain the entire replica status (including
// connection details). Never format them or use panicking conversions.
fn field(row: &Row, name: &str) -> Result<String> {
    row.get_opt(name)
        .and_then(std::result::Result::ok)
        .ok_or_else(|| "missing or invalid position field".into())
}

fn coordinate(row: &Row, file: &str, pos: &str) -> Result<String> {
    let name = field(row, file)?;
    let offset = field(row, pos)?
        .parse::<u64>()
        .ok()
        .filter(|&n| n >= 4)
        .ok_or("invalid binlog offset")?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        return Err("unsupported binlog basename".into());
    }
    Ok(format!(
        "SOURCE_LOG_FILE = \"{name}\"\nSOURCE_LOG_POS = {offset}\n"
    ))
}

// A configured worker count alone cannot rule out gaps left by a previous
// parallel applier. Require one untagged contiguous prefix per UUID.
fn prefix(set: &str, uuid: &str) -> bool {
    let mut found = false;
    for entry in set.split(',') {
        let Some((id, interval)) = entry.split_once(':') else {
            return false;
        };
        if interval != "1"
            && !interval
                .strip_prefix("1-")
                .and_then(|end| end.parse::<u64>().ok())
                .is_some_and(|n| n > 1)
        {
            return false;
        }
        found |= id == uuid;
    }
    found
}

impl Capture {
    pub(super) fn parse(args: &[String]) -> Result<(&[String], Option<Self>)> {
        match args {
            [rest @ .., flag, mode] if flag == "--snapshot-position" => Ok((
                rest,
                Some(match mode.as_str() {
                    "local" => Self::Local,
                    "replica" => Self::Replica,
                    _ => return Err(HELP.into()),
                }),
            )),
            _ => Ok((args, None)),
        }
    }

    // Called on the FTWRL owner after ALL readers have opened their views.
    pub(super) fn read(self, c: &mut Conn) -> Result<String> {
        let (major, minor, _) = c.server_version();
        let query = match (major, minor) {
            (8, 0) => "SHOW MASTER STATUS",
            (8, 4) => "SHOW BINARY LOG STATUS",
            _ => return Err("snapshot position requires MySQL 8.0 or 8.4".into()),
        };
        let rows: Vec<Row> = source(c.query(query))?;
        let [status] = rows.as_slice() else {
            return Err("requires enabled binary log".into());
        };
        let local = coordinate(status, "File", "Position")?;
        let set = field(status, "Executed_Gtid_Set")?.replace(",\n", ",");
        if !set
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b":,_-".contains(&b))
        {
            return Err("invalid executed GTID set".into());
        }
        let mut output = format!("[source]\n{local}executed_gtid_set = \"{set}\"\n");
        if matches!(self, Self::Replica) {
            let rows: Vec<Row> = source(c.query("SHOW REPLICA STATUS"))?;
            let [row] = rows.as_slice() else {
                return Err("requires exactly one replica channel".into());
            };
            let safe: Option<u8> = source(c.query_first(
                "SELECT @@global.gtid_mode='ON' AND @@global.replica_parallel_workers<=1
                 AND COUNT(*)=1 AND MIN(CHANNEL_NAME='' AND GTID_ONLY IN ('0','NO','OFF'))=1
                 FROM performance_schema.replication_connection_configuration",
            ))?;
            if safe != Some(1)
                || !field(row, "Channel_Name")?.is_empty()
                || field(row, "Replica_SQL_Running")? != "No"
                || field(row, "Last_SQL_Errno")? != "0"
                || field(row, "Auto_Position")? != "1"
                || !prefix(&set, &field(row, "Source_UUID")?)
            {
                return Err("requires a clean stopped single-worker default replica with contiguous GTIDs and persisted coordinates".into());
            }
            output.push_str("\n[replication]\n");
            output.push_str(&coordinate(
                row,
                "Relay_Source_Log_File",
                "Exec_Source_Log_Pos",
            )?);
        }
        Ok(output)
    }
}

#[test]
fn reject_gaps_and_ambiguous_history() {
    assert!(prefix("a:1,b:1-20", "b"));
    for set in ["a:1", "b:2-5", "b:1-3:5", "b:tag:1", "b:1-2:4-6", "a:2,b:1"] {
        assert!(!prefix(set, "b"));
    }
}
