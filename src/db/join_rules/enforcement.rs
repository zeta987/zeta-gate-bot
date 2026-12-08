use super::{Db, DbError, MINING_INTERVAL, decode_rule};
use crate::db::members::{JOIN_RULE_VETERAN_AGE, store_ban};
use crate::join_rules::JoinRule;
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

impl Db {
    pub(crate) async fn join_rule_exempt(&self, chat: i64, user: i64, at: i64) -> Result<bool, DbError> {
        self.call(move |conn| join_rule_exempt(conn, chat, user, at)).await
    }

    pub(crate) async fn join_rule_active(&self, rule_id: i64, chat: i64, user: i64, at: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            if join_rule_exempt(conn, chat, user, at)? {
                return Ok(false);
            }
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM join_rules WHERE id=?1 AND state='active')",
                [rule_id],
                |row| row.get(0),
            )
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
    ) -> Result<(), DbError> {
        let user_id = user.id;
        let name = match user.last_name.as_deref().filter(|last| !last.is_empty()) {
            Some(last) if user.first_name.is_empty() => last.to_owned(),
            Some(last) => format!("{} {last}", user.first_name),
            None => user.first_name.clone(),
        };
        let username = user.username.clone();
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let changed = tx.execute(
                "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,'ban',?4,?4)
                 ON CONFLICT(rule_id,chat_id,user_id,action) DO UPDATE SET last_at=excluded.last_at
                 WHERE excluded.last_at>last_at",
                params![rule_id, chat, user_id, at],
            )?;
            if changed > 0 {
                store_ban(&tx, chat, user_id, &name, username.as_deref(), at, None)?;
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
            }
            tx.commit()
        }).await
    }

    pub(crate) async fn has_join_rule_ban_hit(&self, rule_id: i64, chat: i64, user: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM join_rule_hits h JOIN bans b USING(chat_id,user_id)
                 WHERE h.rule_id=?1 AND h.chat_id=?2 AND h.user_id=?3 AND h.action='ban'
                     AND b.banned_at=h.last_at AND b.by_id IS NULL)",
                params![rule_id, chat, user],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn invalidate_native_join_rule_ban(&self, chat: i64, user: i64, at: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "DELETE FROM bans AS b WHERE b.chat_id=?1 AND b.user_id=?2 AND b.by_id IS NULL AND b.banned_at<=?3
                 AND EXISTS (SELECT 1 FROM join_rule_hits h WHERE h.chat_id=b.chat_id AND h.user_id=b.user_id
                     AND h.action='ban' AND h.last_at=b.banned_at)",
                params![chat, user, at],
            )?;
            Ok(())
        })
        .await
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
                         (n.chat_id,n.user_id,n.banned_at) AND b.by_id IS NULL)",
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
