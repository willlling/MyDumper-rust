use super::{
    bounded, source, thread, Conn, Duration, Instant, OptsBuilder, Queryable, Result, LOCK_BUDGET,
};

#[path = "cancel.rs"]
mod cancel;

pub(super) const USAGE: &str =
    "append --long-query-guard SECONDS (1..86400) [--long-query-wait SECONDS (0..300)] [--kill-long-queries TICKET (requires positive wait, see docs/query-guard.md)]";

#[derive(Debug, PartialEq)]
pub(super) struct Guard {
    ticket: Option<cancel::Ticket>,
    age: u32,
    wait: Duration,
}

fn seconds(value: &str, min: u32, max: u32) -> Result<u32> {
    value
        .parse()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or(USAGE.into())
}

impl Guard {
    pub(super) fn parse(args: &[String]) -> Result<(&[String], Option<Self>)> {
        let Some(index) = args.iter().position(|arg| arg.starts_with("--long-query-")) else {
            return Ok((args, None));
        };
        let (prefix, options) = args.split_at(index);
        let [flag, n, rest @ ..] = options else {
            return Err(USAGE.into());
        };
        if flag != "--long-query-guard" {
            return Err(USAGE.into());
        }
        let age = seconds(n, 1, 86400)?;
        let (rest, ticket) = match rest {
            [prefix @ .., flag, value] if flag == "--kill-long-queries" => {
                (prefix, Some(cancel::Ticket::parse(value)?))
            }
            _ => (rest, None),
        };
        let wait = match rest {
            [] => 0,
            [flag, n] if flag == "--long-query-wait" => seconds(n, 0, 300)?,
            _ => return Err(USAGE.into()),
        };
        if ticket.is_some() && wait == 0 {
            return Err(USAGE.into());
        }
        Ok((
            prefix,
            Some(Self {
                ticket,
                age,
                wait: Duration::from_secs(wait.into()),
            }),
        ))
    }

    pub(super) fn check(&self, opts: OptsBuilder, db: &str) -> Result<()> {
        let mut observer = source(Conn::new(bounded(opts, LOCK_BUDGET)))?;
        // Even an account without PROCESS can query PROCESSLIST. Require an
        // exact, unambiguous direct grant before accepting an empty sample.
        let grants: Option<u64> = source(observer.query_first(
            "SELECT COUNT(*) FROM information_schema.user_privileges
             WHERE privilege_type='PROCESS'
             AND LENGTH(CURRENT_USER())-LENGTH(REPLACE(CURRENT_USER(),'@',''))=1
             AND CAST(grantee AS BINARY)=CAST(CONCAT(CHAR(39),
                 REPLACE(CURRENT_USER(),'@',CONCAT(CHAR(39),'@',CHAR(39))),CHAR(39)) AS BINARY)",
        ))?;
        if grants != Some(1) {
            return Err("long query guard requires direct global PROCESS privilege".into());
        }
        let deadline = Instant::now() + self.wait;
        if let Some(ticket) = &self.ticket {
            ticket.cancel(&mut observer, db, self.age, deadline)?;
        }
        loop {
            // One aggregate row only. Never fetch INFO or session identities.
            let sample: Option<(u64, u64)> = source(observer.query_first(format!(
                "SELECT COUNT(IF(ID=CONNECTION_ID(),1,NULL)),
                        COUNT(IF(ID<>CONNECTION_ID() AND COMMAND IN ('Query','Execute','Prepare','Fetch')
                                 AND TIME >= {},1,NULL))
                 FROM information_schema.processlist", self.age
            )))?;
            let Some((1, active)) = sample else {
                return Err("long query guard could not verify process list".into());
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !self.wait.is_zero() && remaining.is_zero() {
                return Err("long query guard wait expired".into());
            }
            if active == 0 {
                return Ok(());
            }
            if remaining.is_zero() {
                return Err("long query guard detected active statements".into());
            }
            if self.ticket.is_some() {
                return Err("active statements after cancellation".into());
            }
            thread::sleep(remaining.min(Duration::from_millis(250)));
            if Instant::now() >= deadline {
                return Err("long query guard wait expired".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_suffix_preserves_parallel_options() {
        let parse = |s: &str| {
            let args = s.split_whitespace().map(String::from).collect::<Vec<_>>();
            Guard::parse(&args).map(|(prefix, guard)| (prefix.join(" "), guard))
        };
        let base = "--threads 2 --allow-global-read-lock --split-primary-key";
        assert_eq!(parse(base).unwrap(), (base.into(), None));
        assert_eq!(
            parse(&format!("{base} --long-query-guard 1")).unwrap(),
            (
                base.into(),
                Some(Guard {
                    ticket: None,
                    age: 1,
                    wait: Duration::ZERO
                })
            )
        );
        assert_eq!(
            parse("--long-query-guard 86400 --long-query-wait 300")
                .unwrap()
                .1,
            Some(Guard {
                ticket: None,
                age: 86400,
                wait: Duration::from_secs(300)
            })
        );
        for invalid in [
            "--long-query-guard",
            "--long-query-guard 0",
            "--long-query-guard 86401",
            "--long-query-wait 0",
            "--long-query-guard 1 --long-query-wait 301",
            "--long-query-guard 1 --long-query-wait -1",
            "--long-query-guard 1 --long-query-guard 2",
            "--long-query-guard 1 --long-query-wait 1 --long-query-wait 2",
        ] {
            assert!(parse(invalid).is_err());
        }
    }
}
