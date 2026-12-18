//! One dedicated connection, one exact COM_QUERY, no retries.
use super::{source, Conn, Duration, Instant, Queryable, Result, USAGE};
use myloader_rs::identifier;

#[derive(Debug, PartialEq)]
pub(super) struct Ticket {
    server: String,
    connection: u32,
    thread: u64,
    event: u64,
    registration: String,
    statement: String,
    table: String,
}

fn number(s: &str) -> Result<u64> {
    s.parse::<u64>()
        .ok()
        .filter(|n| *n > 0 && n.to_string() == s)
        .ok_or(USAGE.into())
}

impl Ticket {
    pub(super) fn parse(input: &str) -> Result<Self> {
        let fields: Vec<_> = input.split(':').collect();
        let [uuid, conn, thread, event, nonce, mode, table] = fields.as_slice() else {
            return Err(USAGE.into());
        };
        if uuid.split('-').map(str::len).ne([8, 4, 4, 4, 12])
            || !uuid.bytes().all(|c| c == b'-' || c.is_ascii_hexdigit())
            || nonce.len() != 32
            || !nonce
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            || !identifier(table)
        {
            return Err(USAGE.into());
        }
        let registration = format!("md:{nonce}");
        let projection = match *mode {
            "scan" => "*",
            "count" | "paced" => "COUNT(*)",
            _ => return Err(USAGE.into()),
        };
        let predicate = if *mode == "paced" {
            " WHERE SLEEP(1)=0"
        } else {
            ""
        };
        Ok(Self {
            server: uuid.to_string(),
            connection: number(conn)?.try_into().map_err(|_| USAGE)?,
            thread: number(thread)?,
            event: number(event)?,
            statement: format!("SELECT /*{registration}*/ {projection} FROM `{table}`{predicate}"),
            table: table.to_string(),
            registration,
        })
    }

    // Compare both full texts on-server. The aggregate must see the observer,
    // the sole aged command and exactly one matching current event.
    fn verify(&self, c: &mut Conn, db: &str, age: u32) -> Result<()> {
        let sample: Option<(u64, u64, u64)> = source(c.exec_first(
            "SELECT COUNT(IF(p.ID=CONNECTION_ID(),1,NULL)),
                    COUNT(IF(p.ID<>CONNECTION_ID() AND p.COMMAND IN ('Query','Execute','Prepare','Fetch')
                             AND (p.TIME>=? OR p.TIME IS NULL),1,NULL)),
                    COUNT(IF(BINARY @@server_uuid=? AND p.ID=? AND p.ID<>CONNECTION_ID()
                      AND p.ID=IS_USED_LOCK(?) AND p.COMMAND='Query' AND p.TIME>=?
                      AND BINARY p.USER=BINARY SUBSTRING_INDEX(CURRENT_USER(),'@',1)
                      AND BINARY p.DB=? AND BINARY p.INFO=?
                      AND BINARY t.PROCESSLIST_INFO=BINARY p.INFO
                      AND t.THREAD_ID=? AND t.TYPE='FOREGROUND' AND t.INSTRUMENTED='YES'
                      AND (SELECT COUNT(*) FROM performance_schema.setup_consumers
                           WHERE NAME IN ('global_instrumentation','thread_instrumentation',
                             'events_transactions_current','events_statements_current') AND ENABLED='YES')=4
                      AND s.EVENT_ID=? AND s.END_EVENT_ID IS NULL AND s.NESTING_EVENT_ID IS NULL
                      AND s.EVENT_NAME='statement/sql/select' AND BINARY s.SQL_TEXT=?
                      AND BINARY s.CURRENT_SCHEMA=? AND s.OBJECT_TYPE IS NULL
                      AND x.STATE='ACTIVE' AND x.END_EVENT_ID IS NULL
                      AND x.ACCESS_MODE='READ ONLY' AND x.AUTOCOMMIT='YES'
                      AND x.NESTING_EVENT_ID=s.EVENT_ID
                      AND (SELECT COUNT(*) FROM performance_schema.variables_by_thread v
                           WHERE v.THREAD_ID=t.THREAD_ID AND v.VARIABLE_NAME IN ('autocommit','transaction_read_only')
                           AND v.VARIABLE_VALUE='ON')=2
                      AND EXISTS(SELECT 1 FROM information_schema.tables b
                           WHERE BINARY b.TABLE_SCHEMA=BINARY p.DB AND BINARY b.TABLE_NAME=?
                           AND b.TABLE_TYPE='BASE TABLE' AND b.ENGINE='InnoDB')
                      ,1,NULL))
              FROM information_schema.processlist p
              LEFT JOIN performance_schema.threads t ON t.PROCESSLIST_ID=p.ID
              LEFT JOIN performance_schema.events_statements_current s ON s.THREAD_ID=t.THREAD_ID
              LEFT JOIN performance_schema.events_transactions_current x ON x.THREAD_ID=t.THREAD_ID",
            (
                age, &self.server, self.connection, &self.registration, age, db,
                &self.statement, self.thread, self.event, &self.statement, db, &self.table,
            ),
        ))?;
        if sample != Some((1, 1, 1)) {
            return Err("registered read or exclusive guard match not verified".into());
        }
        Ok(())
    }

    pub(super) fn cancel(&self, c: &mut Conn, db: &str, age: u32, deadline: Instant) -> Result<()> {
        if !matches!(c.server_version(), (8, 0 | 4, _)) {
            return Err("registered reads require MySQL 8.0 or 8.4".into());
        }
        let reload: Option<u64> = source(c.query_first(
            "SELECT COUNT(*) FROM information_schema.user_privileges
             WHERE privilege_type='RELOAD' AND BINARY grantee=BINARY CONCAT(CHAR(39),
             REPLACE(CURRENT_USER(),'@',CONCAT(CHAR(39),'@',CHAR(39))),CHAR(39))",
        ))?;
        if reload != Some(1) {
            return Err("registered read cancellation requires direct RELOAD".into());
        }
        preflight(deadline, || self.verify(c, db, age))?;
        // MySQL cannot condition this on EVENT_ID. The registrant must stay
        // connected and never submit another command, even on natural EOF.
        source(c.query_drop(format!("KILL QUERY {}", self.connection)))?;
        loop {
            let ended: Option<(u64, u64)> = source(c.exec_first(
                "SELECT COUNT(*),COUNT(IF(t.PROCESSLIST_COMMAND='Sleep'
                    AND s.END_EVENT_ID IS NOT NULL AND s.MYSQL_ERRNO=1317,1,NULL))
                 FROM performance_schema.threads t
                 JOIN performance_schema.events_statements_current s USING(THREAD_ID)
                 WHERE BINARY @@server_uuid=? AND t.PROCESSLIST_ID=? AND t.THREAD_ID=?
                   AND s.EVENT_ID=? AND t.PROCESSLIST_ID=IS_USED_LOCK(?)",
                (
                    &self.server,
                    self.connection,
                    self.thread,
                    self.event,
                    &self.registration,
                ),
            ))?;
            match ended {
                Some((1, 1)) => return Ok(()),
                Some((1, 0)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25))
                }
                _ => return Err("registered read interruption not confirmed".into()),
            }
        }
    }
}

fn preflight(deadline: Instant, mut verify: impl FnMut() -> Result<()>) -> Result<()> {
    // Re-sample the entire guard, including other databases, before sending.
    for _ in 0..2 {
        verify()?;
        if Instant::now() >= deadline {
            return Err("long query guard wait expired".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::Guard;
    const VALID: &str =
        "aa123456-abcd-1234-1234-123456abcdef:11:12:13:0123456789abcdef0123456789abcdef:scan:t";

    #[test]
    fn exactly_one_explicit_ticket_with_bounded_guard() {
        let parse = |s: &str| {
            let args = s.split_whitespace().map(String::from).collect::<Vec<_>>();
            Guard::parse(&args).is_ok_and(|(prefix, g)| prefix.is_empty() && g.is_some())
        };
        let flags = "--long-query-guard 2 --long-query-wait 5 --kill-long-queries";
        assert!(parse(&format!("{flags} {VALID}")));
        assert!(!parse(&format!(
            "{flags} {VALID} --kill-long-queries {VALID}"
        )));
        assert!(!parse(&format!(
            "--long-query-guard 1 --kill-long-queries {VALID}"
        )));
        assert!(!parse(&format!("--kill-long-queries {VALID}")));
        for invalid in ["", "11", "all", "uuid:11:12:13"] {
            assert!(!parse(&format!("{flags} {invalid}")));
        }
        for (from, to) in [
            (":11:", ":0:"),
            (":11:", ":4294967296:"),
            (":12:", ":+1:"),
            (":13:", ":0:"),
            (":scan:", ":delete:"),
            (":t", ":t;"),
            ("aa123456", "aa"),
            ("abcdef:scan", "abc:scan"),
        ] {
            assert!(Ticket::parse(&VALID.replace(from, to)).is_err());
        }
    }

    #[test]
    fn late_or_changed_observation_fails_closed() {
        assert!(preflight(Instant::now(), || Ok(())).is_err());
        let mut samples = 0;
        let result = preflight(Instant::now() + Duration::from_secs(1), || {
            samples += 1;
            if samples == 2 {
                Err("event changed".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(samples, 2);
        assert!(result.is_err());
    }
}
