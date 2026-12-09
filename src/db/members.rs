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
        "INSERT INTO bans (chat_id, user_id, name, username, banned_at, by_id) VALUES (?,?,?,?,?,?)
         ON CONFLICT(chat_id, user_id) DO UPDATE SET name=excluded.name, username=excluded.username,
         banned_at=excluded.banned_at, by_id=excluded.by_id, join_rule_id=NULL",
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

    pub async fn remove_ban(&self, chat_id: i64, user_id: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute("DELETE FROM bans WHERE chat_id=? AND user_id=?", [chat_id, user_id])?;
            Ok(())
        })
        .await
    }

    pub async fn recent_bans(&self, chat_id: i64, limit: i64) -> Result<Vec<BanRecord>, DbError> {
        self.call(move |conn| {
            conn.prepare(
                "SELECT user_id, name, username, banned_at FROM bans WHERE chat_id=? ORDER BY banned_at DESC LIMIT ?",
            )?
            .query_map([chat_id, limit], BanRecord::from_row)?
            .collect()
        })
        .await
    }

    pub async fn find_bans(&self, chat_id: i64, query: &str, limit: i64) -> Result<Vec<BanRecord>, DbError> {
        let needle = format!("%{}%", query.trim().trim_start_matches('@').to_lowercase());
        self.call(move |conn| {
            conn.prepare(
                "SELECT user_id, name, username, banned_at FROM bans WHERE chat_id=? AND \
                 (lower(name) LIKE ? OR username LIKE ?) ORDER BY banned_at DESC LIMIT ?",
            )?
            .query_map(params![chat_id, needle, needle, limit], BanRecord::from_row)?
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
