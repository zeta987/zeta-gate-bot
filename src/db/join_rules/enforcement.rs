use super::lifecycle::legacy_shadow_hourly_rate;
use super::recovery::has_join_rule_exemption;
use super::{Db, DbError, MINING_INTERVAL, decode_rule};
use crate::bot::texts;
use crate::db::members::{JOIN_RULE_VETERAN_AGE, store_ban};
use crate::join_rules::{JoinRule, is_holdout};
use crate::tg::types::User;
use rusqlite::{Connection, OptionalExtension, params};

const NOTICE_ATTEMPTS: i64 = 2;

pub(crate) struct JoinRuleNotice {
    pub rule_id: i64,
    pub chat: i64,
    pub user: i64,
    pub rule: JoinRule,
    pub name: String,
    banned_at: i64,
    attempt: i64,
}

pub(super) fn join_rule_exempt(conn: &Connection, chat: i64, user: i64, at: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM member_meta WHERE chat_id=?1 AND user_id=?2
             AND (approved OR clean_msgs>=3 OR join_rule_veteran OR passed_direct))
         OR EXISTS(SELECT 1 FROM members WHERE chat_id=?1 AND user_id=?2 AND joined_at<=?3)
         OR EXISTS(SELECT 1 FROM sessions WHERE chat_id=?1 AND user_id=?2 AND kind='direct' AND status='passed')",
        params![chat, user, at.saturating_sub(JOIN_RULE_VETERAN_AGE)],
        |row| row.get(0),
    )
}

fn active_for_member(conn: &Connection, rule: i64, chat: i64, user: i64, at: i64) -> rusqlite::Result<bool> {
    if has_join_rule_exemption(conn, rule, chat, user, at)? {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM join_rules WHERE id=?1 AND state='active' AND state_changed_at<=?2)",
        params![rule, at],
        |row| row.get(0),
    )
}

fn suspend_on_spike(conn: &Connection, rule: i64, at: i64) -> rusqlite::Result<Option<String>> {
    let bans: i64 = conn
        .prepare_cached(
            "SELECT count(DISTINCT user_id) FROM join_rule_hits WHERE rule_id=?1 AND action='ban'
         AND last_at>?2 AND last_at<=?3",
        )?
        .query_row(params![rule, at.saturating_sub(MINING_INTERVAL), at], |row| row.get(0))?;
    if bans <= 10 {
        return Ok(None);
    }
    let Some((shadow_since, activated, saved_rate)) = conn
        .query_row(
            "SELECT shadow_since,state_changed_at,shadow_hourly_rate FROM join_rules WHERE id=?1 AND state='active'",
            [rule],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let rate = match saved_rate {
        Some(rate) => rate,
        None => legacy_shadow_hourly_rate(conn, rule, shadow_since, activated)?,
    };
    if bans as f64 <= 3.0 * rate {
        return Ok(None);
    }
    let reason = texts::join_rule_spike_reason(bans, rate);
    conn.execute(
        "UPDATE join_rules SET state='suspended',state_changed_at=?2,suspension_reason=?3 WHERE id=?1",
        params![rule, at, reason],
    )?;
    Ok(Some(reason))
}

impl Db {
    pub(crate) async fn join_rule_exempt(&self, chat: i64, user: i64, at: i64) -> Result<bool, DbError> {
        self.call(move |conn| join_rule_exempt(conn, chat, user, at)).await
    }

    pub(crate) async fn select_join_rule_ban(
        &self,
        matching: &[i64],
        sid: &str,
        chat: i64,
        user: i64,
        at: i64,
    ) -> Result<Option<i64>, DbError> {
        let matching = matching.to_vec();
        let sid = sid.to_owned();
        self.call(move |conn| {
            let tx = conn.transaction()?;
            if join_rule_exempt(&tx, chat, user, at)? {
                return Ok(None);
            }
            let mut ban = None;
            let mut holdout = false;
            for rule in matching {
                if !active_for_member(&tx, rule, chat, user, at)? {
                    continue;
                }
                if is_holdout(rule, user) {
                    tx.execute(
                        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at,holdout_sid)
                         VALUES(?1,?2,?3,'holdout',?4,?4,?5) ON CONFLICT(rule_id,chat_id,user_id,action)
                         DO UPDATE SET last_at=excluded.last_at,holdout_sid=excluded.holdout_sid
                         WHERE excluded.last_at>=last_at",
                        params![rule, chat, user, at, sid],
                    )?;
                    holdout = true;
                } else if ban.is_none() {
                    ban = Some(rule);
                }
            }
            tx.commit()?;
            Ok(if holdout { None } else { ban })
        })
        .await
    }

    pub(crate) async fn record_join_rule_ban(
        &self,
        rule_id: i64,
        chat: i64,
        user: &User,
        at: i64,
        raid: Option<i64>,
        has_notice: bool,
    ) -> Result<Option<String>, DbError> {
        let user_id = user.id;
        let name = match user.last_name.as_deref().filter(|last| !last.is_empty()) {
            Some(last) if user.first_name.is_empty() => last.to_owned(),
            Some(last) => format!("{} {last}", user.first_name),
            None => user.first_name.clone(),
        };
        let username = user.username.clone();
        self.change_join_rules(move |conn| {
            let tx = conn.transaction()?;
            let changed = tx.execute(
                "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,'ban',?4,?4)
                 ON CONFLICT(rule_id,chat_id,user_id,action) DO UPDATE SET last_at=excluded.last_at
                 WHERE excluded.last_at>last_at",
                params![rule_id, chat, user_id, at],
            )?;
            let suspension = if changed > 0 {
                store_ban(&tx, chat, user_id, &name, username.as_deref(), at, None)?;
                tx.execute(
                    "UPDATE bans SET join_rule_id=?3 WHERE (chat_id,user_id)=(?1,?2)",
                    params![chat, user_id, rule_id],
                )?;
                if let Some(raid) = raid {
                    tx.execute(
                        "UPDATE gate_raids SET rule_bans=rule_bans+1 WHERE id=?1 AND chat_id=?2",
                        params![raid, chat],
                    )?;
                }
                if has_notice {
                    tx.execute(
                        "INSERT INTO join_rule_ban_notices(rule_id,chat_id,user_id,banned_at,retry_at)
                         VALUES(?1,?2,?3,?4,?4) ON CONFLICT(rule_id,chat_id,user_id)
                         DO UPDATE SET banned_at=excluded.banned_at,retry_at=excluded.retry_at,attempt=0",
                        params![rule_id, chat, user_id, at],
                    )?;
                }
                suspend_on_spike(&tx, rule_id, at)?
            } else {
                None
            };
            tx.commit()?;
            Ok(suspension)
        }).await
    }

    pub(crate) async fn due_join_rule_notices(&self, now: i64) -> Result<Vec<(i64, i64, i64)>, DbError> {
        self.call(move |conn| {
            conn.execute(
                "DELETE FROM join_rule_ban_notices WHERE attempt>=?1 AND retry_at<=?2",
                params![NOTICE_ATTEMPTS, now],
            )?;
            conn.prepare_cached(
                "SELECT rule_id,chat_id,user_id FROM join_rule_ban_notices WHERE attempt<?1 AND retry_at<=?2
                 ORDER BY retry_at,rule_id,chat_id,user_id",
            )?
            .query_map(params![NOTICE_ATTEMPTS, now], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect()
        })
        .await
    }

    pub(crate) async fn claim_join_rule_notice(
        &self,
        rule_id: i64,
        chat: i64,
        user: i64,
        now: i64,
    ) -> Result<Option<JoinRuleNotice>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM join_rule_ban_notices AS n WHERE rule_id=?1 AND chat_id=?2 AND user_id=?3
                     AND NOT EXISTS (SELECT 1 FROM bans b WHERE (b.chat_id,b.user_id,b.banned_at) =
                         (n.chat_id,n.user_id,n.banned_at) AND b.by_id IS NULL
                         AND (b.join_rule_id IS NULL OR b.join_rule_id=n.rule_id))",
                params![rule_id, chat, user],
            )?;
            let claim = tx.query_row(
                "UPDATE join_rule_ban_notices SET attempt=attempt+1,retry_at=?5
                 WHERE rule_id=?1 AND chat_id=?2 AND user_id=?3 AND retry_at<=?4 AND attempt<?6 RETURNING banned_at,attempt",
                params![rule_id, chat, user, now, now.saturating_add(MINING_INTERVAL), NOTICE_ATTEMPTS],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            ).optional()?;
            let notice = if let Some((banned_at, attempt)) = claim {
                let mut stmt = tx.prepare_cached(
                    "SELECT r.id,r.traits,r.cutoff,r.state,b.name FROM join_rules r LEFT JOIN bans b
                         ON b.chat_id=?2 AND b.user_id=?3 AND b.banned_at=?4 WHERE r.id=?1",
                )?;
                let mut rows = stmt.query(params![rule_id, chat, user, banned_at])?;
                if let Some(row) = rows.next()? && let Some(stored) = decode_rule(row).1 {
                    let name = row.get::<_, Option<String>>(4)?.unwrap_or_else(|| user.to_string());
                    Some(JoinRuleNotice { rule_id, chat, user, rule: stored.rule, name, banned_at, attempt })
                } else {
                    None
                }
            } else {
                None
            };
            tx.commit()?;
            Ok(notice)
        }).await
    }

    pub(crate) async fn finish_join_rule_notice(
        &self,
        notice: &JoinRuleNotice,
        retry_at: Option<i64>,
    ) -> Result<(), DbError> {
        let &JoinRuleNotice {
            rule_id,
            chat,
            user,
            banned_at,
            attempt,
            ..
        } = notice;
        self.call(move |conn| {
            if let Some(retry_at) = retry_at && attempt < NOTICE_ATTEMPTS {
                conn.execute(
                    "UPDATE join_rule_ban_notices SET retry_at=?6 WHERE (rule_id,chat_id,user_id,banned_at,attempt)
                         =(?1,?2,?3,?4,?5)",
                    params![rule_id, chat, user, banned_at, attempt, retry_at],
                )?;
            } else {
                conn.execute(
                    "DELETE FROM join_rule_ban_notices WHERE (rule_id,chat_id,user_id,banned_at,attempt)=(?1,?2,?3,?4,?5)",
                    params![rule_id, chat, user, banned_at, attempt],
                )?;
            }
            Ok(())
        }).await
    }
}
