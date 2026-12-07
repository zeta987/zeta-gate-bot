//! Decision-judge verdict cache and daily call counts (schema v4).

use rusqlite::{OptionalExtension, Transaction, params};

use super::{Db, DbError};

const DAY: i64 = 86_400;
/// Usage rows are kept for this many days for cost reviews.
const USAGE_RETENTION_DAYS: i64 = 31;

/// A cached judge verdict: `spam` when the probability reached the provider's review cut.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CachedVerdict {
    pub spam: bool,
    pub p: f32,
}

/// The UTC calendar day (`YYYY-MM-DD`) that contains a Unix timestamp.
pub fn utc_day(unix: i64) -> String {
    // Howard Hinnant's days-to-civil conversion.
    let z = unix.div_euclid(DAY) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

impl Db {
    /// Read an unexpired cache entry; `spam_only` ignores clean verdicts.
    pub async fn judge_cache_get(
        &self,
        key: String,
        now: i64,
        spam_only: bool,
    ) -> Result<Option<CachedVerdict>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT verdict, p FROM judge_cache WHERE key=? AND expires_at>? AND (?=0 OR verdict='spam')",
                params![key, now, spam_only],
                |row| {
                    Ok(CachedVerdict {
                        spam: row.get::<_, String>(0)? == "spam",
                        p: row.get(1)?,
                    })
                },
            )
            .optional()
        })
        .await
    }

    /// Store one verdict under each key, replacing older entries.
    pub async fn judge_cache_put(
        &self,
        keys: Vec<String>,
        provider: &'static str,
        verdict: CachedVerdict,
        now: i64,
        ttl_secs: i64,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            for key in keys {
                tx.execute(
                    "INSERT INTO judge_cache(key,provider,verdict,p,created_at,expires_at) VALUES(?,?,?,?,?,?)
                     ON CONFLICT(key) DO UPDATE SET provider=excluded.provider, verdict=excluded.verdict,
                         p=excluded.p, created_at=excluded.created_at, expires_at=excluded.expires_at",
                    params![
                        key,
                        provider,
                        if verdict.spam { "spam" } else { "clean" },
                        verdict.p,
                        now,
                        now.saturating_add(ttl_secs)
                    ],
                )?;
            }
            tx.commit()
        })
        .await
    }

    /// Count one outbound call for `provider` if today's total over all providers is below `cap`.
    pub async fn judge_reserve_call(&self, provider: &'static str, now: i64, cap: i64) -> Result<bool, DbError> {
        let day = utc_day(now);
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let used: i64 = tx.query_row(
                "SELECT COALESCE(SUM(calls),0) FROM judge_usage WHERE day=?",
                [&day],
                |row| row.get(0),
            )?;
            if used >= cap {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO judge_usage(day,provider,calls) VALUES(?,?,1)
                 ON CONFLICT(day,provider) DO UPDATE SET calls=calls+1",
                params![day, provider],
            )?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    /// Calls counted per provider on the UTC day containing `now`.
    pub async fn judge_usage(&self, now: i64) -> Result<Vec<(String, i64)>, DbError> {
        let day = utc_day(now);
        self.call(move |conn| {
            let mut statement =
                conn.prepare("SELECT provider, calls FROM judge_usage WHERE day=? ORDER BY provider")?;
            statement
                .query_map([&day], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .await
    }
}

pub(super) fn prune(tx: &Transaction<'_>, now: i64) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM judge_cache WHERE expires_at<=?", [now])?;
    tx.execute(
        "DELETE FROM judge_usage WHERE day<?",
        [utc_day(now.saturating_sub(USAGE_RETENTION_DAYS * DAY))],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::utc_day;

    #[test]
    fn utc_days_follow_the_civil_calendar() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(-1), "1969-12-31");
        assert_eq!(utc_day(951_782_400), "2000-02-29");
        assert_eq!(utc_day(1_796_342_399), "2026-12-03");
        assert_eq!(utc_day(1_796_342_400), "2026-12-04");
    }
}
