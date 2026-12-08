use super::lifecycle::legacy_shadow_hourly_rate;
use super::pending::{PendingJoinRuleBan, current_pending_ban, remove_pending_ban};
use super::{Db, DbError, MINING_INTERVAL, decode_rule};
use crate::bot::texts;
use crate::db::learner_features::ensure_chat_key;
use crate::db::members::{JOIN_RULE_VETERAN_AGE, store_ban};
use crate::join_rules::{JoinRule, is_holdout};
use crate::tg::types::User;
use rusqlite::{Connection, OptionalExtension, params};

const NOTICE_ATTEMPTS: i64 = 2;
const LEGACY_RAID_BANS: &str = "
    WITH hit_times(rule_id,chat_id,user_id,banned_at,last_non_raid_ban_at) AS (
        SELECT rule_id,chat_id,user_id,first_at,last_non_raid_ban_at FROM join_rule_hits WHERE action='ban'
        UNION ALL
        SELECT rule_id,chat_id,user_id,last_at,last_non_raid_ban_at FROM join_rule_hits
        WHERE action='ban' AND last_at>first_at
    ), legacy_raid_bans AS (
        SELECT r.id AS raid_id,h.rule_id,h.chat_id,h.user_id,h.banned_at
        FROM hit_times h JOIN gate_raids r ON r.chat_id=h.chat_id AND r.started_at<=h.banned_at
             AND (r.ended_at IS NULL OR h.banned_at<r.ended_at)
        WHERE h.last_non_raid_ban_at IS NOT h.banned_at
    )";

pub(super) fn recover_legacy_raid_bans(conn: &Connection) -> rusqlite::Result<()> {
    // Older hits kept only their first and latest timestamps. Recover those provable events
    // without replacing the raid's original cumulative count or guessing intervening bans.
    conn.execute_batch(&format!(
        "{LEGACY_RAID_BANS}
         UPDATE join_rule_hits AS h SET last_raid_ban_at=recovered.banned_at
         FROM (
             SELECT rule_id,chat_id,user_id,max(banned_at) AS banned_at
             FROM legacy_raid_bans GROUP BY rule_id,chat_id,user_id
         ) recovered
         WHERE (h.rule_id,h.chat_id,h.user_id,h.action)=(recovered.rule_id,recovered.chat_id,recovered.user_id,'ban');
         {LEGACY_RAID_BANS}
         INSERT INTO join_rule_raid_counts(raid_id,rule_id,bans)
         SELECT raid_id,rule_id,count(*) FROM legacy_raid_bans GROUP BY raid_id,rule_id
         ON CONFLICT(raid_id,rule_id) DO NOTHING;
         {LEGACY_RAID_BANS}
         UPDATE join_rule_ban_notices AS n SET attempt=max(attempt,{NOTICE_ATTEMPTS}) WHERE EXISTS (
             SELECT 1 FROM legacy_raid_bans h
             WHERE (h.rule_id,h.chat_id,h.user_id,h.banned_at)=(n.rule_id,n.chat_id,n.user_id,n.banned_at)
         );",
    ))
}

pub(crate) struct SelectedJoinRuleBan {
    pub rule_id: i64,
    pub(super) siblings: Vec<i64>,
    pub(super) observed_at: i64,
}

enum BanOrigin {
    Accepted {
        chat: i64,
        at: i64,
    },
    Recovered {
        ban: super::JoinRuleBan,
        raid_id: Option<i64>,
        raid_key: Option<String>,
        now: i64,
    },
}

pub(crate) struct JoinRuleNotice {
    pub rule_id: i64,
    pub chat: i64,
    pub user: i64,
    pub rule: JoinRule,
    pub name: String,
    banned_at: i64,
    attempt: i64,
}

pub(crate) struct RaidRuleBans {
    pub rule_id: i64,
    pub rule: JoinRule,
    pub count: i64,
}

pub(super) fn join_rule_exempt(conn: &Connection, chat: i64, user: i64, at: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM member_meta WHERE chat_id=?1 AND user_id=?2
             AND (approved OR clean_msgs>=3 OR join_rule_veteran OR passed_direct))
         OR EXISTS(SELECT 1 FROM members WHERE chat_id=?1 AND user_id=?2 AND joined_at<=?3)
         OR EXISTS(SELECT 1 FROM sessions WHERE chat_id=?1 AND user_id=?2 AND kind='direct' AND status='passed')
         OR EXISTS(SELECT 1 FROM join_rule_exemptions WHERE (chat_id,user_id)=(?1,?2) AND until>?4)",
        params![chat, user, at.saturating_sub(JOIN_RULE_VETERAN_AGE), at],
        |row| row.get(0),
    )
}

fn active_at(conn: &Connection, rule: i64, at: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM join_rules WHERE id=?1 AND state='active' AND state_changed_at<=?2)",
        params![rule, at],
        |row| row.get(0),
    )
}

pub(super) fn active_raid_at(conn: &Connection, chat: i64, at: i64) -> rusqlite::Result<Option<(i64, String)>> {
    conn.query_row(
        "SELECT id,id || ':' || started_at FROM gate_raids WHERE chat_id=?1 AND started_at<=?2 AND ended_at IS NULL",
        params![chat, at],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

fn recent_raid_ban_count(conn: &Connection, rule: i64, at: i64) -> rusqlite::Result<i64> {
    conn.prepare_cached(
        "SELECT count(DISTINCT user_id) FROM join_rule_hits WHERE rule_id=?1 AND action='ban'
         AND last_raid_ban_at>?2 AND last_raid_ban_at<=?3",
    )?
    .query_row(params![rule, at.saturating_sub(MINING_INTERVAL), at], |row| row.get(0))
}

fn suspend_at_raid_ceiling(conn: &Connection, rule: i64, at: i64, limit: i64) -> rusqlite::Result<Option<String>> {
    let count = recent_raid_ban_count(conn, rule, at)?;
    if count < limit {
        return Ok(None);
    }
    let reason = texts::join_rule_raid_ceiling_reason(count, limit);
    let changed = conn.execute(
        "UPDATE join_rules SET state='suspended',state_changed_at=max(state_changed_at,?2),suspension_reason=?3
         WHERE id=?1 AND (state='active' OR state='shadow' AND EXISTS (
             SELECT 1 FROM join_rule_holdout_reviews q WHERE q.rule_id=join_rules.id
         ))",
        params![rule, at, reason],
    )?;
    Ok((changed != 0).then_some(reason))
}

fn suspend_on_spike(conn: &Connection, rule: i64, at: i64) -> rusqlite::Result<Option<String>> {
    let bans: i64 = conn
        .prepare_cached(
            "SELECT count(DISTINCT user_id) FROM join_rule_hits WHERE rule_id=?1 AND action='ban'
             AND last_non_raid_ban_at>?2 AND last_non_raid_ban_at<=?3",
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
    pub(crate) async fn check_raid_ban_ceiling(
        &self,
        rule: i64,
        chat: i64,
        at: i64,
        limit: i64,
    ) -> Result<Option<String>, DbError> {
        // An active rule can already be at the ceiling after a configuration change or a holdout review.
        let reached = self
            .call(move |conn| {
                Ok(active_raid_at(conn, chat, at)?.is_some() && recent_raid_ban_count(conn, rule, at)? >= limit)
            })
            .await?;
        if !reached {
            return Ok(None);
        }
        self.change_join_rules(move |conn| suspend_at_raid_ceiling(conn, rule, at, limit))
            .await
    }

    pub(crate) async fn join_rule_exempt(&self, chat: i64, user: i64, at: i64) -> Result<bool, DbError> {
        self.call(move |conn| join_rule_exempt(conn, chat, user, at)).await
    }

    pub(crate) async fn filter_active_join_rules(
        &self,
        candidates: Vec<i64>,
        chat: i64,
        user: i64,
        at: i64,
    ) -> Result<Vec<i64>, DbError> {
        self.call(move |conn| {
            let mut active = Vec::new();
            if join_rule_exempt(conn, chat, user, at)? {
                return Ok(active);
            }
            for rule in candidates {
                if active_at(conn, rule, at)? {
                    active.push(rule);
                }
            }
            Ok(active)
        })
        .await
    }

    pub(crate) async fn join_rule_holdout_key(&self, admin_chat: i64, at: i64) -> Result<[u8; 32], DbError> {
        self.call(move |conn| {
            ensure_chat_key(conn, admin_chat, at)?
                .try_into()
                .map_err(|_| rusqlite::Error::InvalidQuery)
        })
        .await
    }

    pub(crate) async fn select_join_rule_ban(
        &self,
        key: [u8; 32],
        matching: &[i64],
        sid: &str,
        chat: i64,
        user: i64,
        at: i64,
    ) -> Result<Option<SelectedJoinRuleBan>, DbError> {
        let matching = matching.to_vec();
        let sid = sid.to_owned();
        self.call(move |conn| {
            let tx = conn.transaction()?;
            if join_rule_exempt(&tx, chat, user, at)? {
                return Ok(None);
            }
            let holdout = is_holdout(&key, chat, user);
            let mut ban = None;
            let mut siblings = Vec::new();
            for rule in matching {
                if !active_at(&tx, rule, at)? {
                    continue;
                }
                if holdout {
                    tx.execute(
                        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at,holdout_sid)
                         VALUES(?1,?2,?3,'holdout',?4,?4,?5) ON CONFLICT(rule_id,chat_id,user_id,action)
                         DO UPDATE SET last_at=excluded.last_at,holdout_sid=excluded.holdout_sid
                         WHERE excluded.last_at>=last_at",
                        params![rule, chat, user, at, sid],
                    )?;
                } else if ban.is_none() {
                    ban = Some(rule);
                } else {
                    siblings.push(rule);
                }
            }
            tx.commit()?;
            Ok(ban.map(|rule_id| SelectedJoinRuleBan {
                rule_id,
                siblings,
                observed_at: at,
            }))
        })
        .await
    }

    pub(crate) async fn record_join_rule_ban(
        &self,
        selection: &SelectedJoinRuleBan,
        chat: i64,
        user: &User,
        at: i64,
        raid_ceiling: i64,
        has_notice: bool,
    ) -> Result<Option<String>, DbError> {
        self.write_join_rule_ban(
            selection,
            user,
            BanOrigin::Accepted { chat, at },
            raid_ceiling,
            has_notice,
        )
        .await
        .map(|(reason, _)| reason)
    }

    pub(crate) async fn recover_pending_join_rule_ban(
        &self,
        pending: &PendingJoinRuleBan,
        user: &User,
        now: i64,
        raid_ceiling: i64,
        has_notice: bool,
    ) -> Result<(Option<String>, Vec<i64>), DbError> {
        self.write_join_rule_ban(
            &pending.selection,
            user,
            BanOrigin::Recovered {
                ban: pending.ban,
                raid_id: pending.raid_id,
                raid_key: pending.raid_key.clone(),
                now,
            },
            raid_ceiling,
            has_notice,
        )
        .await
    }

    async fn write_join_rule_ban(
        &self,
        selection: &SelectedJoinRuleBan,
        user: &User,
        origin: BanOrigin,
        raid_ceiling: i64,
        has_notice: bool,
    ) -> Result<(Option<String>, Vec<i64>), DbError> {
        let SelectedJoinRuleBan {
            rule_id,
            observed_at,
            ref siblings,
        } = *selection;
        let siblings = siblings.clone();
        let user_id = user.id;
        let name = match user.last_name.as_deref().filter(|last| !last.is_empty()) {
            Some(last) if user.first_name.is_empty() => last.to_owned(),
            Some(last) => format!("{} {last}", user.first_name),
            None => user.first_name.clone(),
        };
        let username = user.username.clone();
        self.change_join_rules(move |conn| {
            let tx = conn.transaction()?;
            let recovered = matches!(origin, BanOrigin::Recovered { .. });
            let (chat, at, now, raid, raid_key) = match origin {
                BanOrigin::Accepted { chat, at } => {
                    let (raid, key) = active_raid_at(&tx, chat, at)?.unzip();
                    (chat, at, at, raid, key)
                }
                BanOrigin::Recovered {
                    ban,
                    raid_id,
                    raid_key,
                    now,
                } => {
                    if current_pending_ban(&tx, ban.chat, ban.user)? != Some(ban) {
                        remove_pending_ban(&tx, ban)?;
                        tx.commit()?;
                        return Ok((None, Vec::new()));
                    }
                    (ban.chat, ban.banned_at, now, raid_id, raid_key)
                }
            };
            let changed = tx.execute(
                "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at,
                     last_non_raid_ban_at,last_raid_ban_at,last_ban_raid_key)
                 VALUES(?1,?2,?3,'ban',?4,?4,?5,?6,?7)
                 ON CONFLICT(rule_id,chat_id,user_id,action) DO UPDATE SET last_at=excluded.last_at,
                     last_non_raid_ban_at=coalesce(excluded.last_non_raid_ban_at,last_non_raid_ban_at),
                     last_raid_ban_at=coalesce(excluded.last_raid_ban_at,last_raid_ban_at),
                     last_ban_raid_key=excluded.last_ban_raid_key
                 WHERE excluded.last_at>last_at",
                params![
                    rule_id,
                    chat,
                    user_id,
                    at,
                    raid.is_none().then_some(at),
                    raid.map(|_| at),
                    raid_key
                ],
            )?;
            let suspension = if changed > 0 {
                super::record_join_rule_shadows(&tx, siblings, chat, user_id, observed_at, true)?;
                store_ban(&tx, chat, user_id, &name, username.as_deref(), at, None)?;
                tx.execute(
                    "UPDATE bans SET join_rule_id=?3 WHERE (chat_id,user_id)=(?1,?2)",
                    params![chat, user_id, rule_id],
                )?;
                if let Some(raid) = raid {
                    // A recovered intent can outlive its raid, whose SQLite ID may then be reused.
                    if tx.execute(
                        "UPDATE gate_raids SET rule_bans=rule_bans+1 WHERE id=?1 AND chat_id=?2
                             AND started_at<=?3 AND (ended_at IS NULL OR ended_at>=?3)
                             AND (?4 IS NULL OR id || ':' || started_at=?4)",
                        params![raid, chat, at, raid_key],
                    )? != 0
                    {
                        tx.execute(
                            "INSERT INTO join_rule_raid_counts(raid_id,rule_id,bans) VALUES(?1,?2,1)
                             ON CONFLICT(raid_id,rule_id) DO UPDATE SET bans=bans+1",
                            params![raid, rule_id],
                        )?;
                    }
                    tx.execute(
                        "DELETE FROM join_rule_ban_notices WHERE (rule_id,chat_id,user_id)=(?1,?2,?3)",
                        params![rule_id, chat, user_id],
                    )?;
                    if at > now.saturating_sub(MINING_INTERVAL) {
                        suspend_at_raid_ceiling(&tx, rule_id, now, raid_ceiling)?
                    } else {
                        None
                    }
                } else {
                    if has_notice {
                        tx.execute(
                            "INSERT INTO join_rule_ban_notices(rule_id,chat_id,user_id,banned_at,retry_at)
                         VALUES(?1,?2,?3,?4,?4) ON CONFLICT(rule_id,chat_id,user_id)
                         DO UPDATE SET banned_at=excluded.banned_at,retry_at=excluded.retry_at,attempt=0",
                            params![rule_id, chat, user_id, at],
                        )?;
                    }
                    if at > now.saturating_sub(MINING_INTERVAL) {
                        suspend_on_spike(&tx, rule_id, now)?
                    } else {
                        None
                    }
                }
            } else {
                None
            };
            tx.execute(
                "DELETE FROM join_rule_pending_bans
                 WHERE (chat_id,user_id,rule_id)=(?1,?2,?3) AND requested_at<=?4",
                params![chat, user_id, rule_id, at],
            )?;
            let prompts = if recovered {
                tx.prepare_cached(
                    "UPDATE sessions SET status='cancelled',decided_at=?3,reason='join_rule_ban'
                     WHERE (chat_id,user_id)=(?1,?2) AND kind='direct' AND status IN ('pending','review')
                     RETURNING prompt_message_id",
                )?
                .query_map(params![chat, user_id, now], |row| row.get::<_, Option<i64>>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .filter(|&id| id != 0)
                .collect()
            } else {
                Vec::new()
            };
            tx.commit()?;
            Ok((suspension, prompts))
        })
        .await
    }

    pub(crate) async fn raid_rule_bans(&self, raid: i64, limit: usize) -> Result<(Vec<RaidRuleBans>, usize), DbError> {
        self.call(move |conn| {
            let mut query = conn.prepare_cached(
                "SELECT r.id,r.traits,r.cutoff,r.state,c.bans FROM join_rule_raid_counts c
                 JOIN join_rules r ON r.id=c.rule_id WHERE c.raid_id=?1 ORDER BY c.bans DESC,r.id",
            )?;
            let mut rows = query.query([raid])?;
            let mut rules = Vec::new();
            let mut omitted = 0;
            while let Some(row) = rows.next()? {
                if rules.len() < limit
                    && let Some(rule) = decode_rule(row).1
                {
                    rules.push(RaidRuleBans {
                        rule_id: rule.id,
                        rule: rule.rule,
                        count: row.get(4)?,
                    });
                } else {
                    omitted += 1;
                }
            }
            Ok((rules, omitted))
        })
        .await
    }

    pub(crate) async fn due_join_rule_notices(&self, now: i64) -> Result<Vec<(i64, i64, i64)>, DbError> {
        self.call(move |conn| {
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
                "UPDATE join_rule_ban_notices AS n SET attempt=?4
                 WHERE rule_id=?1 AND chat_id=?2 AND user_id=?3 AND attempt<?4
                     AND NOT EXISTS (SELECT 1 FROM bans b WHERE (b.chat_id,b.user_id,b.banned_at) =
                         (n.chat_id,n.user_id,n.banned_at) AND b.by_id IS NULL
                         AND (b.join_rule_id IS NULL OR b.join_rule_id=n.rule_id))",
                params![rule_id, chat, user, NOTICE_ATTEMPTS],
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
            if let Some(retry_at) = retry_at
                && attempt < NOTICE_ATTEMPTS
            {
                conn.execute(
                    "UPDATE join_rule_ban_notices SET retry_at=?6 WHERE (rule_id,chat_id,user_id,banned_at,attempt)
                         =(?1,?2,?3,?4,?5)",
                    params![rule_id, chat, user, banned_at, attempt, retry_at],
                )?;
            } else {
                // Keep terminal notices with their hit while excluding them from future delivery retries.
                conn.execute(
                    "UPDATE join_rule_ban_notices SET attempt=?6 WHERE (rule_id,chat_id,user_id,banned_at,attempt)
                         =(?1,?2,?3,?4,?5)",
                    params![rule_id, chat, user, banned_at, attempt, NOTICE_ATTEMPTS],
                )?;
            }
            Ok(())
        })
        .await
    }
}
