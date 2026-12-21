use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use super::{Db, DbError, sweep_state};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub chat_id: i64,
    pub user_id: i64,
    pub joined_at: Option<i64>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BanRecord {
    pub user_id: i64,
    pub name: Option<String>,
    pub username: Option<String>,
    pub banned_at: i64,
}

impl BanRecord {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            user_id: row.get(0)?,
            name: row.get(1)?,
            username: row.get(2)?,
            banned_at: row.get(3)?,
        })
    }
}

pub(super) fn store_ban(
    conn: &Connection,
    chat_id: i64,
    user_id: i64,
    name: &str,
    username: Option<&str>,
    now: i64,
    by_id: Option<i64>,
) -> rusqlite::Result<()> {
    let username = username.filter(|name| !name.is_empty()).map(str::to_lowercase);
    conn.execute(
        "INSERT INTO bans (chat_id, user_id, name, username, banned_at, by_id, unban_stamp) VALUES (?,?,?,?,?,?,random())
         ON CONFLICT(chat_id, user_id) DO UPDATE SET name=excluded.name, username=excluded.username,
         banned_at=excluded.banned_at, by_id=excluded.by_id, join_rule_id=NULL, unban_stamp=excluded.unban_stamp",
        params![chat_id, user_id, name, username, now, by_id],
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KickPrompt {
    pub id: String,
    pub chat_id: i64,
    pub actor_id: i64,
    pub target_id: i64,
    pub target_message_id: i64,
    pub cooldown_until: i64,
    pub created_at: i64,
    pub state: String,
}

impl KickPrompt {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            chat_id: row.get("chat_id")?,
            actor_id: row.get("actor_id")?,
            target_id: row.get("target_id")?,
            target_message_id: row.get("target_message_id")?,
            cooldown_until: row.get("cooldown_until")?,
            created_at: row.get("created_at")?,
            state: row.get("state")?,
        })
    }
}

fn upsert_username(conn: &Connection, username: Option<&str>, user_id: i64, now: i64) -> rusqlite::Result<()> {
    if let Some(name) = username.filter(|name| !name.is_empty()) {
        conn.execute(
            "INSERT INTO usernames (username, user_id, updated_at) VALUES (?,?,?) \
             ON CONFLICT(username) DO UPDATE SET user_id=excluded.user_id, updated_at=excluded.updated_at",
            params![name.to_lowercase(), user_id, now],
        )?;
    }
    Ok(())
}

pub(super) const JOIN_RULE_VETERAN_AGE: i64 = 30 * crate::learner_features::DAY;

impl Db {
    pub async fn record_join(
        &self,
        chat_id: i64,
        user_id: i64,
        joined_at: i64,
        source: &str,
        username: Option<&str>,
        full_name: &str,
    ) -> Result<(), DbError> {
        let source = source.to_owned();
        let username = username.map(str::to_owned);
        let full_name = full_name.to_owned();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Once observed, Veteran tenure protects later rejoins even if they happen in quick succession.
            tx.execute(
                "INSERT INTO member_meta(chat_id,user_id,join_rule_veteran)
                 SELECT chat_id,user_id,1 FROM members WHERE chat_id=?1 AND user_id=?2 AND joined_at<=?3
                 ON CONFLICT(chat_id,user_id) DO UPDATE SET join_rule_veteran=1 WHERE join_rule_veteran=0",
                params![chat_id, user_id, joined_at.saturating_sub(JOIN_RULE_VETERAN_AGE)],
            )?;
            let changed: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM members WHERE chat_id=? AND user_id=?
                    AND (joined_at IS NOT ? OR source IS NOT ?))",
                params![chat_id, user_id, joined_at, source],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO members (chat_id, user_id, joined_at, source, username, full_name, updated_at) \
                 VALUES (?,?,?,?,?,?,?) ON CONFLICT(chat_id, user_id) DO UPDATE SET joined_at=excluded.joined_at, \
                 source=excluded.source, username=excluded.username, full_name=excluded.full_name, \
                 updated_at=excluded.updated_at",
                params![chat_id, user_id, joined_at, source, username, full_name, joined_at],
            )?;
            if changed {
                sweep_state::advance_member_generation(&tx, chat_id, user_id)?;
            }
            tx.execute(
                "INSERT INTO member_joins(chat_id,user_id,joined_at) VALUES (?,?,?) ON CONFLICT DO NOTHING",
                params![chat_id, user_id, joined_at],
            )?;
            upsert_username(&tx, username.as_deref(), user_id, joined_at)?;
            tx.commit()
        })
        .await
    }

    /// Remember a member without inventing a join date.
    pub async fn record_seen(
        &self,
        chat_id: i64,
        user_id: i64,
        username: Option<&str>,
        full_name: &str,
        now: i64,
    ) -> Result<(), DbError> {
        let username = username.map(str::to_owned);
        let full_name = full_name.to_owned();
        self.call(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO members (chat_id, user_id, joined_at, source, username, full_name, updated_at) \
                 VALUES (?,?,NULL,'seen',?,?,?) ON CONFLICT(chat_id, user_id) DO UPDATE SET \
                 username=excluded.username, full_name=excluded.full_name, updated_at=excluded.updated_at",
                params![chat_id, user_id, username, full_name, now],
            )?;
            upsert_username(&tx, username.as_deref(), user_id, now)?;
            tx.commit()
        })
        .await
    }

    pub async fn record_leave(&self, chat_id: i64, user_id: i64) -> Result<(), DbError> {
        // Leaving deletes nothing from members, member_meta, messages or cases.
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let changed = tx.execute(
                "UPDATE members SET source='left' WHERE chat_id=? AND user_id=? AND source IS NOT 'left'",
                [chat_id, user_id],
            )?;
            if changed != 0 {
                sweep_state::advance_member_generation(&tx, chat_id, user_id)?;
            }
            tx.commit()
        })
        .await
    }

    pub(crate) async fn record_voluntary_departure(
        &self,
        chat_id: i64,
        user_id: i64,
        left_at: i64,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO member_departures(chat_id,user_id,left_at,voluntary) VALUES (?,?,?,1)
                 ON CONFLICT(chat_id,user_id,left_at) DO UPDATE SET voluntary=1",
                params![chat_id, user_id, left_at],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_member(&self, chat_id: i64, user_id: i64) -> Result<Option<Member>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT chat_id, user_id, joined_at, source FROM members WHERE chat_id=? AND user_id=?",
                [chat_id, user_id],
                |row| {
                    Ok(Member {
                        chat_id: row.get(0)?,
                        user_id: row.get(1)?,
                        joined_at: row.get(2)?,
                        source: row.get(3)?,
                    })
                },
            )
            .optional()
        })
        .await
    }

    pub async fn note_username(&self, username: Option<&str>, user_id: i64, now: i64) -> Result<(), DbError> {
        let username = username.map(str::to_owned);
        self.call(move |conn| upsert_username(conn, username.as_deref(), user_id, now))
            .await
    }

    pub async fn resolve_username(&self, username: &str) -> Result<Option<i64>, DbError> {
        let username = username.trim_start_matches('@').to_lowercase();
        self.call(move |conn| {
            conn.query_row("SELECT user_id FROM usernames WHERE username=?", [username], |row| {
                row.get(0)
            })
            .optional()
        })
        .await
    }

    pub async fn note_chat(&self, chat_id: i64, title: &str, now: i64) -> Result<(), DbError> {
        let title = title.to_owned();
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO chats (chat_id, title, first_seen_at) VALUES (?,?,?) \
                 ON CONFLICT(chat_id) DO UPDATE SET title=excluded.title",
                params![chat_id, title, now],
            )?;
            Ok(())
        })
        .await
    }

    /// Only candidate IDs. Titles and rights must be verified with Telegram.
    pub(crate) async fn sweep_source_ids(&self, admin: i64, limit: usize) -> Result<Vec<i64>, DbError> {
        let limit = i64::try_from(limit).unwrap_or(0);
        self.call(move |conn| {
            conn.prepare("SELECT chat_id FROM chats WHERE chat_id < 0 AND chat_id != ? ORDER BY chat_id LIMIT ?")?
                .query_map(params![admin, limit], |row| row.get(0))?
                .collect()
        })
        .await
    }

    /// Source group title and target name for a delayed card. Either may be missing.
    pub(crate) async fn card_names(&self, chat_id: i64, user_id: i64) -> Result<(String, String), DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT c.title, s.chat_title, m.full_name, b.name, s.user_name, m.username, b.username
                 FROM (SELECT ?1 AS chat_id, ?2 AS user_id)
                 LEFT JOIN chats c USING(chat_id)
                 LEFT JOIN members m USING(chat_id,user_id)
                 LEFT JOIN bans b USING(chat_id,user_id)
                 LEFT JOIN sessions s USING(chat_id,user_id)
                 ORDER BY s.created_at DESC, s.rowid DESC LIMIT 1",
                [chat_id, user_id],
                |row| {
                    let first = |columns: &[usize], id: i64| -> rusqlite::Result<String> {
                        for &column in columns {
                            if let Some(value) = row.get::<_, Option<String>>(column)? {
                                let name = value.trim();
                                // A channel ban can store the bare ID when Telegram gave no title.
                                if !name.is_empty() && name.parse::<i64>().ok() != Some(id) {
                                    return Ok(name.to_owned());
                                }
                            }
                        }
                        Ok(String::new())
                    };
                    let title = first(&[0, 1], chat_id)?;
                    let mut name = first(&[2, 3, 4], user_id)?;
                    if name.is_empty() {
                        let username = first(&[5, 6], user_id)?;
                        let handle = username.trim_start_matches('@');
                        if !handle.is_empty() {
                            name = format!("@{handle}");
                        }
                    }
                    Ok((title, name))
                },
            )
        })
        .await
    }

    /// Reserve a cooldown. Returns zero on success or the seconds remaining on the current reservation.
    pub async fn reserve_cooldown(&self, chat_id: i64, user_id: i64, seconds: i64, now: i64) -> Result<i64, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let until: Option<i64> = tx
                .query_row(
                    "SELECT until FROM cooldowns WHERE chat_id=? AND user_id=?",
                    [chat_id, user_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(until) = until.filter(|&until| until > now) {
                return Ok(until.saturating_sub(now));
            }
            tx.execute(
                "INSERT INTO cooldowns (chat_id, user_id, until) VALUES (?,?,?) \
                 ON CONFLICT(chat_id, user_id) DO UPDATE SET until=excluded.until",
                [chat_id, user_id, now.saturating_add(seconds)],
            )?;
            tx.commit()?;
            Ok(0)
        })
        .await
    }

    /// If a reservation deadline is supplied, clear only that reservation.
    pub async fn clear_cooldown(&self, chat_id: i64, user_id: i64, only_until: Option<i64>) -> Result<(), DbError> {
        self.call(move |conn| {
            match only_until {
                Some(until) => conn.execute(
                    "DELETE FROM cooldowns WHERE chat_id=? AND user_id=? AND until=?",
                    [chat_id, user_id, until],
                )?,
                None => conn.execute(
                    "DELETE FROM cooldowns WHERE chat_id=? AND user_id=?",
                    [chat_id, user_id],
                )?,
            };
            Ok(())
        })
        .await
    }

    pub async fn record_ban(
        &self,
        chat_id: i64,
        user_id: i64,
        name: &str,
        username: Option<&str>,
        now: i64,
        by_id: Option<i64>,
    ) -> Result<(), DbError> {
        let name = name.to_owned();
        let username = username.map(str::to_owned);
        self.call(move |conn| {
            // An accepted ban from another path replaces any older join-rule attempt independently of this write.
            super::join_rules::remove_member_pending_bans(conn, chat_id, user_id, Some(now))?;
            store_ban(conn, chat_id, user_id, &name, username.as_deref(), now, by_id)
        })
        .await
    }

    // The stamp identifies the ban, including replacements within one Telegram second.
    // Callers still authorize the actor and check the target's current membership.
    pub(crate) async fn ban_stamp(&self, chat: i64, user: i64) -> Result<Option<i64>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT unban_stamp FROM bans WHERE chat_id=? AND user_id=? AND unban_stamp IS NOT NULL",
                [chat, user],
                |row| row.get(0),
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn automatic_ban_stamp(&self, chat: i64, user: i64, bot_id: i64) -> Result<Option<i64>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT unban_stamp FROM bans WHERE chat_id=? AND user_id=? AND by_id=?
                 AND join_rule_id IS NULL AND unban_stamp IS NOT NULL",
                [chat, user, bot_id],
                |row| row.get(0),
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn invalidate_unban_stamp(&self, chat: i64, user: i64, at: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE bans SET unban_stamp=NULL WHERE chat_id=? AND user_id=?
                 AND banned_at<=? AND unban_stamp IS NOT NULL",
                [chat, user, at],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn retire_unban_button(&self, chat: i64, user: i64, stamp: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE bans SET unban_stamp=NULL WHERE chat_id=? AND user_id=? AND unban_stamp=?",
                [chat, user, stamp],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn remove_ban(&self, chat_id: i64, user_id: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute("DELETE FROM bans WHERE chat_id=? AND user_id=?", [chat_id, user_id])?;
            Ok(())
        })
        .await
    }

    pub async fn recent_bans(&self, chat_id: i64, limit: i64) -> Result<Vec<BanRecord>, DbError> {
        self.unban_choices(chat_id, None, limit)
            .await
            .map(|rows| rows.into_iter().map(|(record, _)| record).collect())
    }

    pub async fn find_bans(&self, chat_id: i64, query: &str, limit: i64) -> Result<Vec<BanRecord>, DbError> {
        self.unban_choices(chat_id, Some(query), limit)
            .await
            .map(|rows| rows.into_iter().map(|(record, _)| record).collect())
    }

    pub(crate) async fn unban_choices(
        &self,
        chat_id: i64,
        query: Option<&str>,
        limit: i64,
    ) -> Result<Vec<(BanRecord, Option<i64>)>, DbError> {
        let needle = query.map(|q| format!("%{}%", q.trim().trim_start_matches('@').to_lowercase()));
        self.call(move |conn| {
            conn.prepare(
                "SELECT user_id, name, username, banned_at, unban_stamp FROM bans WHERE chat_id=?1
                 AND (?2 IS NULL OR lower(name) LIKE ?2 OR username LIKE ?2) ORDER BY banned_at DESC LIMIT ?3",
            )?
            .query_map(params![chat_id, needle, limit], |row| {
                Ok((BanRecord::from_row(row)?, row.get(4)?))
            })?
            .collect()
        })
        .await
    }

    pub async fn ban_record(&self, chat_id: i64, user_id: i64) -> Result<Option<BanRecord>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT user_id, name, username, banned_at FROM bans WHERE chat_id=? AND user_id=?",
                [chat_id, user_id],
                BanRecord::from_row,
            )
            .optional()
        })
        .await
    }

    pub async fn banned_username(&self, chat_id: i64, username: &str) -> Result<Option<i64>, DbError> {
        let username = username.trim_start_matches('@').to_lowercase();
        self.call(move |conn| {
            conn.query_row(
                "SELECT user_id FROM bans WHERE chat_id=? AND username=?",
                params![chat_id, username],
                |row| row.get(0),
            )
            .optional()
        })
        .await
    }

    pub async fn create_kick_prompt(&self, prompt: &KickPrompt) -> Result<(), DbError> {
        let prompt = prompt.clone();
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO kick_prompts (id, chat_id, actor_id, target_id, target_message_id, cooldown_until, \
                 created_at, state) VALUES (?,?,?,?,?,?,?,?)",
                params![
                    prompt.id,
                    prompt.chat_id,
                    prompt.actor_id,
                    prompt.target_id,
                    prompt.target_message_id,
                    prompt.cooldown_until,
                    prompt.created_at,
                    prompt.state,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Claim a pending prompt at most once, in its original chat and by its owner.
    pub async fn take_kick_prompt(
        &self,
        prompt_id: &str,
        chat_id: i64,
        actor_id: i64,
    ) -> Result<Option<KickPrompt>, DbError> {
        let prompt_id = prompt_id.to_owned();
        self.call(move |conn| {
            conn.query_one(
                "UPDATE kick_prompts SET state='used' WHERE id=? AND chat_id=? AND actor_id=? AND state='pending' \
                 RETURNING *",
                params![prompt_id, chat_id, actor_id],
                KickPrompt::from_row,
            )
            .optional()
        })
        .await
    }

    pub async fn kick_prompt_owner(&self, prompt_id: &str) -> Result<Option<i64>, DbError> {
        let prompt_id = prompt_id.to_owned();
        self.call(move |conn| {
            conn.query_row("SELECT actor_id FROM kick_prompts WHERE id=?", [prompt_id], |row| {
                row.get(0)
            })
            .optional()
        })
        .await
    }

    pub async fn add_failure(&self, chat_id: i64, user_id: i64, now: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO failures (chat_id, user_id, at) VALUES (?,?,?)",
                [chat_id, user_id, now],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn failures_since(&self, chat_id: i64, user_id: i64, since: i64) -> Result<i64, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM failures WHERE chat_id=? AND user_id=? AND at>=?",
                [chat_id, user_id, since],
                |row| row.get(0),
            )
        })
        .await
    }

    pub async fn clear_failures(&self, chat_id: i64, user_id: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute("DELETE FROM failures WHERE chat_id=? AND user_id=?", [chat_id, user_id])?;
            Ok(())
        })
        .await
    }

    pub async fn index_message(
        &self,
        chat_id: i64,
        message_id: i64,
        user_id: i64,
        date: i64,
        service: bool,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT OR IGNORE INTO messages (chat_id, message_id, user_id, date) VALUES (?,?,?,?)",
                [chat_id, message_id, user_id, date],
            )?;
            if service {
                tx.execute(
                    "INSERT OR IGNORE INTO service_messages (chat_id, message_id, date) VALUES (?,?,?)",
                    [chat_id, message_id, date],
                )?;
            }
            tx.commit()
        })
        .await
    }

    pub async fn user_messages(&self, chat_id: i64, user_id: i64, since: i64, limit: i64) -> Result<Vec<i64>, DbError> {
        self.call(move |conn| {
            conn.prepare(
                "SELECT message_id FROM messages WHERE chat_id=? AND user_id=? AND date>=? \
                 ORDER BY message_id DESC LIMIT ?",
            )?
            .query_map([chat_id, user_id, since, limit], |row| row.get(0))?
            .collect()
        })
        .await
    }

    pub async fn forget_messages(&self, chat_id: i64, message_ids: &[i64]) -> Result<(), DbError> {
        if message_ids.is_empty() {
            return Ok(());
        }
        let message_ids = message_ids.to_vec();
        self.call(move |conn| {
            let tx = conn.transaction()?;
            {
                let mut statement = tx.prepare("DELETE FROM messages WHERE chat_id=? AND message_id=?")?;
                for message_id in message_ids {
                    statement.execute([chat_id, message_id])?;
                }
            }
            tx.commit()
        })
        .await
    }

    pub async fn note_ip_user(&self, ip: &str, user_id: i64, now: i64) -> Result<(), DbError> {
        let ip = ip.to_owned();
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO ip_users (ip, user_id, at) VALUES (?,?,?) \
                 ON CONFLICT(ip, user_id) DO UPDATE SET at=excluded.at",
                params![ip, user_id, now],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn ip_user_count(&self, ip: &str, since: i64) -> Result<i64, DbError> {
        let ip = ip.to_owned();
        self.call(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM ip_users WHERE ip=? AND at>=?",
                params![ip, since],
                |row| row.get(0),
            )
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::Db;
    use crate::db::NewSession;

    const CHAT: i64 = -100111;
    const OTHER: i64 = -100112;

    #[tokio::test]
    async fn same_second_bans_get_distinct_stamps_and_choices_read_the_matching_row() {
        let db = Db::open(":memory:").await.unwrap();
        assert_eq!(db.ban_stamp(CHAT, 42).await.unwrap(), None);
        db.record_ban(CHAT, 42, "Alice", Some("alice"), 100, Some(7))
            .await
            .unwrap();
        let first = db.ban_stamp(CHAT, 42).await.unwrap().unwrap();
        assert_eq!(db.automatic_ban_stamp(CHAT, 42, 7).await.unwrap(), Some(first));
        assert_eq!(db.automatic_ban_stamp(CHAT, 42, 8).await.unwrap(), None);
        db.record_ban(CHAT, 42, "Bob", Some("example_seller"), 100, Some(8))
            .await
            .unwrap();
        let second = db.ban_stamp(CHAT, 42).await.unwrap().unwrap();
        assert_ne!(first, second);
        assert_eq!(db.automatic_ban_stamp(CHAT, 42, 7).await.unwrap(), None);
        let record = db.ban_record(CHAT, 42).await.unwrap().unwrap();
        for query in [None, Some("  @SELLER "), Some("bob")] {
            assert_eq!(
                db.unban_choices(CHAT, query, 1).await.unwrap(),
                [(record.clone(), Some(second))]
            );
        }
        db.remove_ban(CHAT, 42).await.unwrap();
        assert_eq!(db.ban_stamp(CHAT, 42).await.unwrap(), None);
        db.record_ban(CHAT, 42, "Bob", None, 100, Some(8)).await.unwrap();
        assert_ne!(db.ban_stamp(CHAT, 42).await.unwrap().unwrap(), second);
    }

    #[tokio::test]
    async fn native_events_invalidate_only_the_matching_ban_at_or_before_the_event() {
        let db = Db::open(":memory:").await.unwrap();
        for (chat, user) in [(CHAT, 42), (OTHER, 42), (CHAT, 43)] {
            db.record_ban(chat, user, "Alice", None, 100, Some(7)).await.unwrap();
        }
        let stamp = db.ban_stamp(CHAT, 42).await.unwrap().unwrap();
        db.invalidate_unban_stamp(CHAT, 42, 99).await.unwrap();
        assert_eq!(db.ban_stamp(CHAT, 42).await.unwrap(), Some(stamp));
        db.invalidate_unban_stamp(CHAT, 42, 100).await.unwrap();
        db.invalidate_unban_stamp(CHAT, 42, 101).await.unwrap();
        assert_eq!(db.ban_stamp(CHAT, 42).await.unwrap(), None);
        assert_eq!(db.automatic_ban_stamp(CHAT, 42, 7).await.unwrap(), None);
        assert!(db.ban_record(CHAT, 42).await.unwrap().is_some());
        assert!(db.ban_stamp(OTHER, 42).await.unwrap().is_some());
        assert!(db.ban_stamp(CHAT, 43).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn card_names_never_borrow_from_another_chat_or_target() {
        let db = Db::open(":memory:").await.unwrap();
        db.note_chat(OTHER, "Other Group", 1).await.unwrap();
        db.record_seen(OTHER, 42, Some("alice"), "Alice", 1).await.unwrap();
        db.record_ban(CHAT, 43, "Bob", None, 1, None).await.unwrap();
        assert_eq!(db.card_names(CHAT, 42).await.unwrap(), (String::new(), String::new()));
        db.note_chat(CHAT, "  Example Group  ", 2).await.unwrap();
        assert_eq!(
            db.card_names(CHAT, 43).await.unwrap(),
            ("Example Group".into(), "Bob".into())
        );
        db.record_ban(CHAT, -123, "-123", None, 3, None).await.unwrap();
        assert_eq!(db.card_names(CHAT, -123).await.unwrap().1, "");
    }

    #[tokio::test]
    async fn card_names_prefer_full_names_then_ban_names_then_handles() {
        let db = Db::open(":memory:").await.unwrap();
        db.note_chat(CHAT, " \t ", 1).await.unwrap();
        db.record_seen(CHAT, 42, Some("alice"), " Alice ", 1).await.unwrap();
        db.record_ban(CHAT, 42, "Ban Name", Some("example_seller"), 2, None)
            .await
            .unwrap();
        assert_eq!(db.card_names(CHAT, 42).await.unwrap(), (String::new(), "Alice".into()));
        db.record_seen(CHAT, 42, Some("alice"), "\u{3000}", 3).await.unwrap();
        assert_eq!(db.card_names(CHAT, 42).await.unwrap().1, "Ban Name");
        db.record_ban(CHAT, 42, " ", Some("example_seller"), 4, None)
            .await
            .unwrap();
        assert_eq!(db.card_names(CHAT, 42).await.unwrap().1, "@alice");
        db.record_seen(CHAT, 42, None, "", 5).await.unwrap();
        assert_eq!(db.card_names(CHAT, 42).await.unwrap().1, "@example_seller");
    }

    #[tokio::test]
    async fn card_names_fall_back_to_the_latest_session_of_this_member() {
        let db = Db::open(":memory:").await.unwrap();
        for (sid, now, user_name) in [("old", 1, "Old Name"), ("new", 2, "Alice")] {
            db.create_session(NewSession {
                sid,
                kind: "direct",
                chat_id: CHAT,
                chat_title: "Example Group",
                user_id: 42,
                user_name,
                now,
                expires_at: now + 60,
                query_id: None,
                user_chat_id: None,
                restore_perms: None,
            })
            .await
            .unwrap();
        }
        assert_eq!(
            db.card_names(CHAT, 42).await.unwrap(),
            ("Example Group".into(), "Alice".into())
        );
        assert_eq!(db.card_names(OTHER, 42).await.unwrap(), (String::new(), String::new()));
        assert_eq!(db.card_names(CHAT, 43).await.unwrap(), (String::new(), String::new()));
        db.note_chat(CHAT, "Current Group", 3).await.unwrap();
        db.record_ban(CHAT, 42, "Ban Name", None, 3, None).await.unwrap();
        assert_eq!(
            db.card_names(CHAT, 42).await.unwrap(),
            ("Current Group".into(), "Ban Name".into())
        );
    }
}
