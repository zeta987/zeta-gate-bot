use rusqlite::{Connection, OptionalExtension, params};

use super::pending::pending_ban;
use super::pending::{current_pending_ban, queue_pending_ban_restore, remove_member_pending_bans, remove_pending_ban};
use super::{Db, DbError, decode_rule};
use crate::db::feedback_receipts::{Receipt, Source};
use crate::join_rules::JoinRule;
use crate::learner_features::DAY;

const APPEAL_WINDOW: i64 = 30 * DAY;
const NATIVE_KICK_SECONDS: i64 = 5;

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

const LAST_BAN_APPLIED_AT: &str =
    "max(h.last_at,coalesce(h.last_raid_ban_at,h.last_at),coalesce(h.last_non_raid_ban_at,h.last_at))";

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
         );
         CREATE TABLE IF NOT EXISTS join_rule_native_bans (
             chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, actor_id INTEGER, banned_at INTEGER NOT NULL,
             PRIMARY KEY(chat_id,user_id)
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
    conn.execute(
        "DELETE FROM join_rule_native_bans WHERE banned_at<?1",
        [now.saturating_sub(DAY)],
    )?;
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

fn current_join_rule_ban(conn: &Connection, chat: i64, user: i64) -> rusqlite::Result<Option<JoinRuleBan>> {
    conn.prepare_cached(
        "SELECT coalesce(b.join_rule_id, (
            SELECT CASE WHEN count(*)=1 THEN min(h.rule_id) END FROM join_rule_hits h
            WHERE (h.chat_id,h.user_id)=(b.chat_id,b.user_id) AND h.action='ban' AND h.last_at=b.banned_at
         )),b.banned_at FROM bans b WHERE (b.chat_id,b.user_id)=(?1,?2) AND b.by_id IS NULL AND NOT EXISTS (
            SELECT 1 FROM cases c WHERE (c.chat_id,c.user_id)=(b.chat_id,b.user_id)
                AND c.state IN ('banned','learned_ban','confirmed')
                AND coalesce(c.decided_at,c.created_at)>=b.banned_at
         )",
    )?
    .query_row(params![chat, user], |row| {
        let banned_at = row.get(1)?;
        Ok(row.get::<_, Option<i64>>(0)?.map(|rule_id| JoinRuleBan {
            rule_id,
            chat,
            user,
            banned_at,
        }))
    })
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
             SELECT h.rule_id FROM join_rule_hits h WHERE h.chat_id=?1 AND h.user_id=?2
                 AND h.first_at<=?3 AND (h.last_at>join_rules.shadow_since
                     OR h.last_at=join_rules.shadow_since AND NOT join_rules.owner_reobserved)
         ) RETURNING id",
    )?;
    let mut ids = stmt
        .query_map(params![chat, user, at, reason], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ids.sort_unstable();
    Ok(ids)
}

fn suspend_released_member_rules(
    conn: &Connection,
    ban: JoinRuleBan,
    now: i64,
    reason: &str,
    pending: bool,
) -> rusqlite::Result<Vec<i64>> {
    let mut suspended = suspend_rules_for_member(conn, ban.chat, ban.user, now, reason)?;
    if pending {
        let mut stmt = conn.prepare_cached(
            "UPDATE join_rules SET state='suspended',state_changed_at=max(state_changed_at,?5),suspension_reason=?6
             WHERE state IN ('active','shadow') AND EXISTS (
                 SELECT 1 FROM join_rule_pending_bans p WHERE (p.chat_id,p.user_id,p.rule_id,p.requested_at)=(?1,?2,?3,?4)
                     AND (id=p.rule_id OR id IN (SELECT value FROM json_each(p.siblings)))
                     AND (p.observed_at>shadow_since OR p.observed_at=shadow_since AND NOT owner_reobserved)
             ) RETURNING id",
        )?;
        let args = params![ban.chat, ban.user, ban.rule_id, ban.banned_at, now, reason];
        for id in stmt.query_map(args, |row| row.get(0))? {
            suspended.push(id?);
        }
        remove_member_pending_bans(conn, ban.chat, ban.user, None)?;
        return Ok(suspended);
    }
    // An intent need not have a hit yet. It must still belong to this observation period.
    let current = conn
        .query_row(
            "SELECT shadow_since<?2 OR shadow_since=?2 AND NOT owner_reobserved FROM join_rules WHERE id=?1",
            params![ban.rule_id, ban.banned_at],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false);
    if current && suspend_rule(conn, ban.rule_id, now, reason)? {
        suspended.push(ban.rule_id);
        suspended.sort_unstable();
    }
    Ok(suspended)
}

impl Db {
    pub(crate) async fn remember_native_member_ban(
        &self,
        chat: i64,
        user: i64,
        actor: Option<i64>,
        at: i64,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO join_rule_native_bans(chat_id,user_id,actor_id,banned_at) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(chat_id,user_id) DO UPDATE SET actor_id=excluded.actor_id,banned_at=excluded.banned_at
                 WHERE excluded.banned_at>=join_rule_native_bans.banned_at",
                params![chat, user, actor, at],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn is_native_kick(&self, chat: i64, user: i64, actor: i64, at: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            // Keep the marker so replayed unban updates are recognized as the same kick.
            let kick = tx
                .query_row(
                    "SELECT banned_at FROM join_rule_native_bans WHERE (chat_id,user_id,actor_id)=(?1,?2,?3)
                     AND banned_at BETWEEN ?5 AND ?4",
                    params![chat, user, actor, at, at.saturating_sub(NATIVE_KICK_SECONDS)],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            if let Some(banned_at) = kick {
                tx.execute(
                    "DELETE FROM bans WHERE (chat_id,user_id,by_id,banned_at)=(?1,?2,?3,?4) AND join_rule_id IS NULL",
                    params![chat, user, actor, banned_at],
                )?;
            }
            tx.commit()?;
            Ok(kick.is_some())
        })
        .await
    }

    pub(crate) async fn prepare_join_rule_bulk_unban(
        &self,
        rule: i64,
        now: i64,
        scope: Option<&str>,
        reason: &'static str,
    ) -> Result<Option<(Vec<JoinRuleBan>, bool)>, DbError> {
        let scope = scope.map(str::to_owned);
        self.change_join_rules(move |conn| {
            let tx = conn.transaction()?;
            let candidates = tx
                .prepare_cached(&format!(
                    "SELECT chat_id,user_id,last_at FROM (
                     SELECT h.chat_id,h.user_id,h.last_at FROM join_rule_hits h LEFT JOIN bans b USING(chat_id,user_id)
                     WHERE h.rule_id=?1 AND h.action='ban' AND (
                         (?4 IS NULL AND {LAST_BAN_APPLIED_AT} BETWEEN ?2 AND ?3)
                         OR (h.last_ban_raid_key=?4 AND {OWNED_BY_HIT} AND NOT {INDEPENDENT_CASE}
                             AND NOT EXISTS (SELECT 1 FROM join_rule_pending_candidates current
                                             WHERE (current.chat_id,current.user_id)=(h.chat_id,h.user_id)))
                     )
                     UNION ALL
                     SELECT p.chat_id,p.user_id,p.requested_at FROM join_rule_pending_candidates p
                     JOIN join_rule_pending_bans q USING(chat_id,user_id)
                     WHERE p.rule_id=?1 AND ((?4 IS NULL AND p.requested_at BETWEEN ?2 AND ?3) OR q.raid_key=?4)
                 ) ORDER BY last_at,chat_id,user_id"
                ))?
                .query_map(params![rule, now.saturating_sub(DAY), now, scope], |row| {
                    Ok(JoinRuleBan {
                        rule_id: rule,
                        chat: row.get(0)?,
                        user: row.get(1)?,
                        banned_at: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if scope.is_some() && candidates.is_empty() {
                return Ok(None);
            }
            let suspended = suspend_rule(&tx, rule, now, reason)?;
            let known = suspended
                || tx.query_row("SELECT EXISTS(SELECT 1 FROM join_rules WHERE id=?1)", [rule], |row| {
                    row.get::<_, bool>(0)
                })?;
            tx.commit()?;
            Ok(known.then_some((candidates, suspended)))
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
        restore: bool,
        review: Option<(JoinRuleBan, i64)>,
    ) -> Result<Option<Vec<i64>>, DbError> {
        self.change_join_rules(move |conn| {
            if !recovery_ready(conn)? {
                return Ok(None);
            }
            let tx = conn.transaction()?;
            let pending = current_pending_ban(&tx, chat, user)?;
            let binding = if restore && let Some(ban) = pending {
                let action = queue_pending_ban_restore(&tx, ban, at)?;
                review.filter(|(expected, _)| *expected == ban)
                    .and_then(|(_, update)| Receipt::pending(&tx, ban, at, Source::CardRelease(update)))
                    .zip(action)
            } else {
                None
            };
            let ban = pending.or(current_join_rule_ban(&tx, chat, user)?);
            let cleared = pending.is_none() && remove_member_pending_bans(&tx, chat, user, None)?;
            let Some(ban) = ban else {
                if cleared {
                    tx.execute("DELETE FROM bans WHERE (chat_id,user_id)=(?1,?2)", [chat, user])?;
                    tx.commit()?;
                    return Ok(Some(Vec::new()));
                }
                return Ok(None);
            };
            if pending.is_none() {
                tx.execute(
                    "INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,created_at)
                     SELECT chat_id,user_id,'join_rule_restore',gate_restore,?5,?5 FROM join_rule_hits
                     WHERE (chat_id,user_id,rule_id,last_at)=(?1,?2,?3,?4) AND action='ban' AND gate_restore IS NOT NULL",
                    params![chat, user, ban.rule_id, ban.banned_at, at],
                )?;
            }
            settle_rule_release(&tx, ban.rule_id, chat, user, at)?;
            let suspended = suspend_released_member_rules(&tx, ban, at, reason, pending.is_some())?;
            tx.commit()?;
            if let Some((receipt, action)) = binding {
                receipt.bind_restore(conn, action);
            }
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
            let pending = pending_ban(conn, chat, user)?;
            if let Some(pending) = &pending {
                if pending.event_at > at {
                    return Ok(());
                }
                remove_pending_ban(conn, pending.ban)?;
            }
            conn.execute(
                "INSERT INTO bans(chat_id,user_id,banned_at,by_id)
                 SELECT ?1,?2,?3,?4 WHERE EXISTS (
                     SELECT 1 FROM join_rule_hits WHERE (chat_id,user_id)=(?1,?2) AND action='ban'
                         AND last_at<=?3
                 ) OR EXISTS (
                     SELECT 1 FROM bans WHERE (chat_id,user_id)=(?1,?2) AND join_rule_id IS NOT NULL
                 ) OR ?5 ON CONFLICT(chat_id,user_id) DO UPDATE SET banned_at=excluded.banned_at,by_id=excluded.by_id,
                     join_rule_id=NULL,unban_stamp=NULL
                     WHERE bans.banned_at<=excluded.banned_at",
                params![chat, user, at, actor, pending.is_some()],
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
            let pending = pending_ban(&tx, chat, user)?;
            let current = pending.map(|row| row.ban).or(current_join_rule_ban(&tx, chat, user)?);
            let join_at = pending.map(|row| row.event_at);
            let Some(ban) = current.filter(|ban| event_at > 0 && join_at.unwrap_or(ban.banned_at) <= event_at) else {
                return Ok(None);
            };
            if pending.is_some() {
                queue_pending_ban_restore(&tx, ban, now)?;
            }
            settle_rule_release(&tx, ban.rule_id, chat, user, now)?;
            let suspended = suspend_released_member_rules(&tx, ban, now, reason, pending.is_some())?;
            tx.commit()?;
            Ok(Some(suspended))
        })
        .await
    }

    pub(crate) async fn release_pending_gate_mute(
        &self,
        chat: i64,
        user: i64,
        event_at: i64,
        reason: &'static str,
        feedback_update: Option<i64>,
    ) -> Result<Option<Vec<i64>>, DbError> {
        self.change_join_rules(move |conn| {
            let tx = conn.transaction()?;
            let Some(pending) = pending_ban(&tx, chat, user)?.filter(|row| row.event_at <= event_at) else {
                return Ok(None);
            };
            let receipt = feedback_update
                .and_then(|update| Receipt::pending(&tx, pending.ban, event_at, Source::NativeRelease(update)));
            settle_rule_release(&tx, pending.ban.rule_id, chat, user, event_at)?;
            let suspended = suspend_released_member_rules(&tx, pending.ban, event_at, reason, true)?;
            tx.commit()?;
            if let Some(receipt) = receipt {
                receipt.record(conn);
            }
            Ok(Some(suspended))
        })
        .await
    }

    pub(crate) async fn join_rule_appeals_for(&self, user: i64, now: i64) -> Result<Vec<JoinRuleAppeal>, DbError> {
        self.call(move |conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "WITH candidates(rule_id,chat_id,user_id,banned_at) AS (
                     SELECT h.rule_id,h.chat_id,h.user_id,h.last_at FROM join_rule_hits h JOIN bans b USING(chat_id,user_id)
                     WHERE h.user_id=?1 AND h.action='ban' AND {LAST_BAN_APPLIED_AT} BETWEEN ?2 AND ?3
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
