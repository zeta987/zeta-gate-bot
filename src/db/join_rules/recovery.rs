use rusqlite::{Connection, OptionalExtension, params};

use super::pending::{current_pending_ban, remove_member_pending_bans, remove_pending_ban};
use super::{Db, DbError, decode_rule};
use crate::join_rules::JoinRule;
use crate::learner_features::DAY;

const APPEAL_WINDOW: i64 = 30 * DAY;

const INDEPENDENT_CASE: &str = "EXISTS (
    SELECT 1 FROM cases c WHERE (c.chat_id,c.user_id)=(h.chat_id,h.user_id)
        AND c.state IN ('banned','learned_ban','confirmed')
        AND coalesce(c.decided_at,c.created_at)>=h.last_at
        AND (b.banned_at IS NULL OR coalesce(c.decided_at,c.created_at)>=b.banned_at)
)";

// Ticket #10 stored timestamps as provenance. Use them only when they identify one rule.
const OWNED_BY_HIT: &str = "b.banned_at=h.last_at AND b.by_id IS NULL AND (
    b.join_rule_id=h.rule_id OR (b.join_rule_id IS NULL AND NOT EXISTS (
        SELECT 1 FROM join_rule_hits other WHERE (other.chat_id,other.user_id)=(b.chat_id,b.user_id)
            AND other.action='ban' AND other.last_at=b.banned_at AND other.rule_id<>h.rule_id
    ))
)";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct JoinRuleBan {
    pub rule_id: i64,
    pub chat: i64,
    pub user: i64,
    pub banned_at: i64,
}

#[derive(PartialEq, Eq)]
pub(crate) enum JoinRuleBanSource {
    Rule,
    Pending,
    Independent,
    Missing,
}

pub(crate) struct JoinRuleAppeal {
    pub ban: JoinRuleBan,
    pub rule: JoinRule,
}

pub(super) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let legacy = has_table(conn, "join_rule_appeals")?
        && !crate::db::migrate::has_column(conn, "join_rule_appeals", "banned_at")?;
    if legacy {
        conn.execute_batch("ALTER TABLE join_rule_appeals RENAME TO join_rule_appeals_legacy;")?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS join_rule_exemptions (
             rule_id INTEGER NOT NULL REFERENCES join_rules(id),
             chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, until INTEGER NOT NULL,
             PRIMARY KEY(rule_id,chat_id,user_id)
         );
         CREATE INDEX IF NOT EXISTS join_rule_exemptions_until ON join_rule_exemptions(until);
         CREATE INDEX IF NOT EXISTS join_rule_exemptions_member ON join_rule_exemptions(chat_id,user_id,until);
         CREATE TABLE IF NOT EXISTS join_rule_appeals (
             rule_id INTEGER NOT NULL REFERENCES join_rules(id),
             chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, at INTEGER NOT NULL,
             banned_at INTEGER,
             PRIMARY KEY(user_id,rule_id,chat_id)
         );
         CREATE TABLE IF NOT EXISTS join_rule_appeal_rate (
             user_id INTEGER PRIMARY KEY, at INTEGER NOT NULL
         );",
    )?;
    if legacy {
        conn.execute(
            "INSERT INTO join_rule_appeal_rate(user_id,at)
             SELECT user_id,max(at) FROM join_rule_appeals_legacy WHERE at>unixepoch()-?1 GROUP BY user_id",
            [DAY],
        )?;
        conn.execute(
            &format!(
                "INSERT INTO join_rule_appeals(rule_id,chat_id,user_id,at)
                 SELECT a.rule_id,a.chat_id,a.user_id,a.at FROM join_rule_appeals_legacy a
                 JOIN join_rule_hits h USING(rule_id,chat_id,user_id) JOIN bans b USING(chat_id,user_id)
                 WHERE h.action='ban' AND a.at>=h.last_at AND {OWNED_BY_HIT} AND NOT {INDEPENDENT_CASE}"
            ),
            [],
        )?;
    }
    Ok(())
}

pub(super) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM join_rule_exemptions WHERE until<=?1", [now])?;
    conn.execute(
        &format!(
            "DELETE FROM join_rule_appeals AS a WHERE NOT EXISTS (
                 SELECT 1 FROM join_rule_hits h JOIN bans b USING(chat_id,user_id)
                 WHERE (h.rule_id,h.chat_id,h.user_id)=(a.rule_id,a.chat_id,a.user_id) AND h.action='ban'
                     AND (a.banned_at=h.last_at OR (a.banned_at IS NULL AND a.at>=h.last_at))
                     AND {OWNED_BY_HIT} AND NOT {INDEPENDENT_CASE}
             ) AND NOT EXISTS (
                 SELECT 1 FROM join_rule_pending_candidates p
                 WHERE (p.rule_id,p.chat_id,p.user_id,p.requested_at)=(a.rule_id,a.chat_id,a.user_id,a.banned_at)
             )"
        ),
        [],
    )?;
    conn.execute(
        "DELETE FROM join_rule_appeal_rate WHERE at<=?1",
        [now.saturating_sub(DAY)],
    )?;
    if has_table(conn, "join_rule_appeals_legacy")? {
        conn.execute(
            "DELETE FROM join_rule_appeals_legacy WHERE at<?1",
            [now.saturating_sub(APPEAL_WINDOW)],
        )?;
    }
    Ok(())
}

fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
}

fn recovery_ready(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT count(*)=2 FROM sqlite_schema WHERE type='table'
            AND name IN ('join_rule_hits','join_rule_exemptions')",
        [],
        |row| row.get(0),
    )
}

fn current_join_rule_ban(conn: &Connection, chat: i64, user: i64) -> rusqlite::Result<Option<i64>> {
    conn.prepare_cached(
        "SELECT coalesce(b.join_rule_id, (
            SELECT CASE WHEN count(*)=1 THEN min(h.rule_id) END FROM join_rule_hits h
            WHERE (h.chat_id,h.user_id)=(b.chat_id,b.user_id) AND h.action='ban' AND h.last_at=b.banned_at
         )) FROM bans b WHERE (b.chat_id,b.user_id)=(?1,?2) AND b.by_id IS NULL AND NOT EXISTS (
            SELECT 1 FROM cases c WHERE (c.chat_id,c.user_id)=(b.chat_id,b.user_id)
                AND c.state IN ('banned','learned_ban','confirmed')
                AND coalesce(c.decided_at,c.created_at)>=b.banned_at
         )",
    )?
    .query_row(params![chat, user], |row| row.get::<_, Option<i64>>(0))
    .optional()
    .map(Option::flatten)
}

fn settle_rule_release(conn: &Connection, rule: i64, chat: i64, user: i64, at: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO join_rule_exemptions(rule_id,chat_id,user_id,until) VALUES(?1,?2,?3,?4)
         ON CONFLICT(rule_id,chat_id,user_id) DO UPDATE SET until=max(until,excluded.until)",
        params![rule, chat, user, at.saturating_add(DAY)],
    )?;
    delete_member_appeals(conn, chat, user)?;
    conn.execute("DELETE FROM bans WHERE (chat_id,user_id)=(?1,?2)", [chat, user])?;
    Ok(())
}

fn delete_member_appeals(conn: &Connection, chat: i64, user: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM join_rule_appeals WHERE (chat_id,user_id)=(?1,?2)",
        [chat, user],
    )?;
    if has_table(conn, "join_rule_appeals_legacy")? {
        conn.execute(
            "DELETE FROM join_rule_appeals_legacy WHERE (chat_id,user_id)=(?1,?2)",
            [chat, user],
        )?;
    }
    Ok(())
}

fn suspend_rule(conn: &Connection, rule: i64, at: i64, reason: &str) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "UPDATE join_rules SET state='suspended',state_changed_at=max(state_changed_at,?2),suspension_reason=?3
         WHERE id=?1 AND state IN ('active','shadow')",
        params![rule, at, reason],
    )? != 0)
}

pub(super) fn suspend_rules_for_member(
    conn: &Connection,
    chat: i64,
    user: i64,
    at: i64,
    reason: &str,
) -> rusqlite::Result<Vec<i64>> {
    let mut stmt = conn.prepare_cached(
        "UPDATE join_rules SET state='suspended',state_changed_at=max(state_changed_at,?3),suspension_reason=?4
         WHERE state IN ('shadow','active') AND id IN (
             SELECT h.rule_id FROM join_rule_hits h WHERE h.chat_id=?1 AND h.user_id=?2 AND h.first_at<=?3
         ) RETURNING id",
    )?;
    let mut ids = stmt
        .query_map(params![chat, user, at, reason], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ids.sort_unstable();
    Ok(ids)
}

impl Db {
    pub(crate) async fn suspend_join_rule_for_bulk_unban(
        &self,
        rule: i64,
        at: i64,
        reason: &'static str,
    ) -> Result<Option<bool>, DbError> {
        self.change_join_rules(move |conn| {
            if suspend_rule(conn, rule, at, reason)? {
                return Ok(Some(true));
            }
            conn.query_row("SELECT false FROM join_rules WHERE id=?1", [rule], |row| row.get(0))
                .optional()
        })
        .await
    }

    pub(crate) async fn recent_join_rule_bans(&self, rule: i64, now: i64) -> Result<Vec<JoinRuleBan>, DbError> {
        self.call(move |conn| {
            conn.prepare_cached(
                "SELECT chat_id,user_id,last_at FROM (
                     SELECT chat_id,user_id,last_at,first_at FROM join_rule_hits
                     WHERE rule_id=?1 AND action='ban' AND first_at BETWEEN ?2 AND ?3
                     UNION ALL
                     SELECT chat_id,user_id,requested_at,requested_at FROM join_rule_pending_candidates
                     WHERE rule_id=?1 AND requested_at BETWEEN ?2 AND ?3
                 ) ORDER BY first_at,chat_id,user_id",
            )?
            .query_map(params![rule, now.saturating_sub(DAY), now], |row| {
                Ok(JoinRuleBan {
                    rule_id: rule,
                    chat: row.get(0)?,
                    user: row.get(1)?,
                    banned_at: row.get(2)?,
                })
            })?
            .collect()
        })
        .await
    }

    pub(crate) async fn join_rule_ban(&self, rule: i64, chat: i64, user: i64) -> Result<Option<JoinRuleBan>, DbError> {
        self.call(move |conn| {
            if let Some(ban) = current_pending_ban(conn, chat, user)?.filter(|ban| ban.rule_id == rule) {
                return Ok(Some(ban));
            }
            conn.query_row(
                "SELECT last_at FROM join_rule_hits WHERE (rule_id,chat_id,user_id)=(?1,?2,?3)
                     AND action='ban'",
                params![rule, chat, user],
                |row| {
                    Ok(JoinRuleBan {
                        rule_id: rule,
                        chat,
                        user,
                        banned_at: row.get(0)?,
                    })
                },
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn join_rule_ban_source(&self, target: JoinRuleBan) -> Result<JoinRuleBanSource, DbError> {
        self.call(move |conn| {
            if let Some(current) = current_pending_ban(conn, target.chat, target.user)? {
                return Ok(if current == target {
                    JoinRuleBanSource::Pending
                } else {
                    JoinRuleBanSource::Missing
                });
            }
            let kind = conn
                .query_row(
                    &format!(
                        "SELECT CASE
                       WHEN (b.by_id IS NOT NULL AND b.banned_at>=h.last_at) OR {INDEPENDENT_CASE} THEN 2
                       WHEN {OWNED_BY_HIT} THEN 1
                       ELSE 0 END
                     FROM join_rule_hits h LEFT JOIN bans b USING(chat_id,user_id)
                     WHERE (h.rule_id,h.chat_id,h.user_id)=(?1,?2,?3) AND h.action='ban' AND h.last_at=?4",
                    ),
                    params![target.rule_id, target.chat, target.user, target.banned_at],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            Ok(match kind {
                Some(1) => JoinRuleBanSource::Rule,
                Some(2) => JoinRuleBanSource::Independent,
                _ => JoinRuleBanSource::Missing,
            })
        })
        .await
    }

    pub(crate) async fn has_current_join_rule_ban(&self, chat: i64, user: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            Ok(recovery_ready(conn)?
                && (current_pending_ban(conn, chat, user)?.is_some()
                    || current_join_rule_ban(conn, chat, user)?.is_some()))
        })
        .await
    }

    pub(crate) async fn finish_join_rule_unban(
        &self,
        chat: i64,
        user: i64,
        at: i64,
        reason: &'static str,
    ) -> Result<Option<Vec<i64>>, DbError> {
        self.change_join_rules(move |conn| {
            if !recovery_ready(conn)? {
                return Ok(None);
            }
            let tx = conn.transaction()?;
            let pending_rule = current_pending_ban(&tx, chat, user)?.map(|ban| ban.rule_id);
            let rule = pending_rule.or(current_join_rule_ban(&tx, chat, user)?);
            remove_member_pending_bans(&tx, chat, user, at)?;
            let Some(rule) = rule else {
                tx.commit()?;
                return Ok(None);
            };
            settle_rule_release(&tx, rule, chat, user, at)?;
            let mut suspended = suspend_rules_for_member(&tx, chat, user, at, reason)?;
            if suspend_rule(&tx, rule, at, reason)? {
                suspended.push(rule);
                suspended.sort_unstable();
            }
            tx.commit()?;
            Ok(Some(suspended))
        })
        .await
    }

    pub(crate) async fn attribute_native_join_rule_reban(
        &self,
        chat: i64,
        user: i64,
        at: i64,
        actor: i64,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            // The native event supersedes the intent even if recording the new ban fails.
            let superseded = remove_member_pending_bans(conn, chat, user, at)?;
            conn.execute(
                "INSERT INTO bans(chat_id,user_id,banned_at,by_id)
                 SELECT ?1,?2,?3,?4 WHERE EXISTS (
                     SELECT 1 FROM join_rule_hits WHERE (chat_id,user_id)=(?1,?2) AND action='ban'
                         AND last_at<=?3
                 ) OR EXISTS (
                     SELECT 1 FROM bans WHERE (chat_id,user_id)=(?1,?2) AND join_rule_id IS NOT NULL
                 ) OR ?5 ON CONFLICT(chat_id,user_id) DO UPDATE SET banned_at=excluded.banned_at,by_id=excluded.by_id,
                     join_rule_id=NULL
                     WHERE bans.banned_at<=excluded.banned_at",
                params![chat, user, at, actor, superseded],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn reconcile_native_join_rule_unban(
        &self,
        chat: i64,
        user: i64,
        event_at: i64,
        now: i64,
        reason: &'static str,
    ) -> Result<Option<Vec<i64>>, DbError> {
        self.change_join_rules(move |conn| {
            if !recovery_ready(conn)? {
                return Ok(None);
            }
            let tx = conn.transaction()?;
            if let Some(ban) = current_pending_ban(&tx, chat, user)?.filter(|ban| ban.banned_at <= event_at) {
                remove_pending_ban(&tx, ban)?;
                settle_rule_release(&tx, ban.rule_id, chat, user, now)?;
                let mut suspended = suspend_rules_for_member(&tx, chat, user, now, reason)?;
                if suspend_rule(&tx, ban.rule_id, now, reason)? {
                    suspended.push(ban.rule_id);
                    suspended.sort_unstable();
                }
                tx.commit()?;
                return Ok(Some(suspended));
            }
            let has_ban_hits = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM join_rule_hits
                    WHERE (chat_id,user_id,action)=(?1,?2,'ban') AND first_at<=?3)",
                params![chat, user, now],
                |row| row.get::<_, bool>(0),
            )?;
            let suspended = has_ban_hits
                .then(|| suspend_rules_for_member(&tx, chat, user, now, reason))
                .transpose()?;
            // A delayed event still suspends the matching rules. Preserve any later recorded ban.
            let near_join_rule = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM bans b WHERE (b.chat_id,b.user_id)=(?1,?2) AND b.banned_at<=?3 AND (
                    b.join_rule_id IS NOT NULL OR EXISTS (SELECT 1 FROM join_rule_hits h
                        WHERE (h.chat_id,h.user_id)=(b.chat_id,b.user_id) AND h.action='ban' AND h.last_at<=b.banned_at)
                ))",
                params![chat, user, event_at],
                |row| row.get::<_, bool>(0),
            )?;
            if near_join_rule {
                if let Some(rule) = current_join_rule_ban(&tx, chat, user)? {
                    settle_rule_release(&tx, rule, chat, user, now)?;
                } else {
                    tx.execute("DELETE FROM bans WHERE (chat_id,user_id)=(?1,?2)", [chat, user])?;
                    delete_member_appeals(&tx, chat, user)?;
                }
            }
            tx.commit()?;
            Ok(suspended)
        })
        .await
    }

    pub(crate) async fn join_rule_appeals_for(&self, user: i64, now: i64) -> Result<Vec<JoinRuleAppeal>, DbError> {
        self.call(move |conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "WITH candidates(rule_id,chat_id,user_id,banned_at) AS (
                     SELECT h.rule_id,h.chat_id,h.user_id,h.last_at FROM join_rule_hits h JOIN bans b USING(chat_id,user_id)
                     WHERE h.user_id=?1 AND h.action='ban' AND h.last_at BETWEEN ?2 AND ?3
                         AND {OWNED_BY_HIT} AND NOT {INDEPENDENT_CASE}
                     UNION
                     SELECT rule_id,chat_id,user_id,requested_at FROM join_rule_pending_candidates
                     WHERE user_id=?1 AND requested_at BETWEEN ?2 AND ?3
                 )
                 SELECT r.id,r.traits,r.cutoff,r.state,h.chat_id,h.banned_at FROM candidates h
                 JOIN join_rules r ON r.id=h.rule_id
                 LEFT JOIN join_rule_appeals a ON (a.rule_id,a.chat_id,a.user_id)=(h.rule_id,h.chat_id,h.user_id)
                     AND (a.banned_at=h.banned_at OR (a.banned_at IS NULL AND a.at>=h.banned_at))
                 ORDER BY a.at IS NOT NULL,h.banned_at DESC,r.id,h.chat_id",
            ))?;
            let mut rows = stmt.query(params![user, now.saturating_sub(APPEAL_WINDOW), now])?;
            let mut candidates = Vec::new();
            while let Some(row) = rows.next()? {
                if let Some(stored) = decode_rule(row).1 {
                    candidates.push(JoinRuleAppeal {
                        ban: JoinRuleBan {
                            rule_id: stored.id,
                            chat: row.get(4)?,
                            user,
                            banned_at: row.get(5)?,
                        },
                        rule: stored.rule,
                    });
                }
            }
            Ok(candidates)
        })
        .await
    }

    pub(crate) async fn claim_join_rule_appeal(&self, target: JoinRuleBan, now: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            if tx.execute(
                "INSERT INTO join_rule_appeal_rate(user_id,at) VALUES(?1,?2)
                 ON CONFLICT(user_id) DO UPDATE SET at=excluded.at WHERE at<=?3",
                params![target.user, now, now.saturating_sub(DAY)],
            )? == 0
            {
                return Ok(false);
            }
            if tx.execute(
                "INSERT INTO join_rule_appeals(rule_id,chat_id,user_id,at,banned_at) VALUES(?1,?2,?3,?4,?5)
                 ON CONFLICT(user_id,rule_id,chat_id) DO UPDATE SET at=excluded.at,banned_at=excluded.banned_at
                 WHERE coalesce(banned_at,at)<excluded.banned_at",
                params![target.rule_id, target.chat, target.user, now, target.banned_at],
            )? == 0
            {
                return Ok(false);
            }
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    pub(crate) async fn has_join_rule_appeal(
        &self,
        target: JoinRuleBan,
        card_banned_at: Option<i64>,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM join_rule_appeals
                    WHERE (rule_id,chat_id,user_id)=(?1,?2,?3) AND banned_at IS ?5
                        AND ((?5 IS NULL AND at>=?4) OR ?5=?4))",
                params![
                    target.rule_id,
                    target.chat,
                    target.user,
                    target.banned_at,
                    card_banned_at
                ],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn release_join_rule_appeal(&self, target: JoinRuleBan, now: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            if tx.execute(
                "DELETE FROM join_rule_appeals WHERE (rule_id,chat_id,user_id,at,banned_at)=(?1,?2,?3,?4,?5)",
                params![target.rule_id, target.chat, target.user, now, target.banned_at],
            )? != 0
            {
                tx.execute(
                    "DELETE FROM join_rule_appeal_rate WHERE (user_id,at)=(?1,?2)",
                    params![target.user, now],
                )?;
            }
            tx.commit()
        })
        .await
    }
}
