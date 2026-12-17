use rusqlite::{Connection, OptionalExtension, Row, ToSql, params, params_from_iter};

use super::join_rules::{NativeHoldoutRelease, settle_pass_join_rules};
use super::{Db, DbError};

pub const ACTIVE: [&str; 2] = ["pending", "review"];
pub(super) const RAID_REMOVAL_PENDING: &str = "raid_removal_pending";

pub(super) fn remember_direct_pass(conn: &Connection, sid: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO member_meta(chat_id,user_id,passed_direct)
         SELECT chat_id,user_id,1 FROM sessions WHERE sid=?1 AND kind='direct' AND status='passed'
         ON CONFLICT(chat_id,user_id) DO UPDATE SET passed_direct=1 WHERE passed_direct=0",
        [sid],
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub sid: String,
    pub kind: String,
    pub chat_id: i64,
    pub chat_title: String,
    pub user_id: i64,
    pub user_name: String,
    pub query_id: Option<String>,
    pub user_chat_id: Option<i64>,
    pub prompt_message_id: Option<i64>,
    pub prompt_at: Option<i64>,
    pub status: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub page_token_hash: Option<String>,
    pub page_ip: Option<String>,
    pub page_ua: Option<String>,
    pub challenges: i64,
    pub attempts: i64,
    pub review_requested: i64,
    pub decided_at: Option<i64>,
    pub reason: Option<String>,
    pub flags: Option<String>,
    pub restore_perms: Option<String>,
}

impl Session {
    pub fn active(&self) -> bool {
        ACTIVE.contains(&self.status.as_str())
    }

    pub(crate) fn raid_removal_pending(&self) -> bool {
        self.reason.as_deref() == Some(RAID_REMOVAL_PENDING)
    }

    pub(crate) fn profile_review(&self) -> bool {
        self.kind == "direct" && self.status == "review" && self.reason.as_deref() == Some("profile_review")
    }

    pub(super) fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            sid: row.get("sid")?,
            kind: row.get("kind")?,
            chat_id: row.get("chat_id")?,
            chat_title: row.get("chat_title")?,
            user_id: row.get("user_id")?,
            user_name: row.get("user_name")?,
            query_id: row.get("query_id")?,
            user_chat_id: row.get("user_chat_id")?,
            prompt_message_id: row.get("prompt_message_id")?,
            prompt_at: row.get("prompt_at")?,
            status: row.get("status")?,
            created_at: row.get("created_at")?,
            expires_at: row.get("expires_at")?,
            page_token_hash: row.get("page_token_hash")?,
            page_ip: row.get("page_ip")?,
            page_ua: row.get("page_ua")?,
            challenges: row.get("challenges")?,
            attempts: row.get("attempts")?,
            review_requested: row.get("review_requested")?,
            decided_at: row.get("decided_at")?,
            reason: row.get("reason")?,
            flags: row.get("flags")?,
            restore_perms: row.get("restore_perms")?,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NewSession<'a> {
    pub sid: &'a str,
    pub kind: &'a str,
    pub chat_id: i64,
    pub chat_title: &'a str,
    pub user_id: i64,
    pub user_name: &'a str,
    pub now: i64,
    pub expires_at: i64,
    pub query_id: Option<&'a str>,
    pub user_chat_id: Option<i64>,
    pub restore_perms: Option<&'a str>,
}

#[derive(Debug, Clone, Copy)]
pub enum SessionCounter {
    Challenges,
    Attempts,
    ReviewRequested,
}

#[derive(Debug, Clone, Copy)]
pub struct Transition<'a> {
    pub to: &'a str,
    pub allowed_from: &'a [&'a str],
    pub now: Option<i64>,
    pub reason: Option<&'a str>,
    pub flags: Option<&'a [String]>,
    pub expires_at: Option<i64>,
}

impl<'a> Transition<'a> {
    pub fn to(status: &'a str) -> Self {
        Self {
            to: status,
            allowed_from: &ACTIVE,
            now: None,
            reason: None,
            flags: None,
            expires_at: None,
        }
    }
}

pub(super) fn encode_flags(flags: &[String]) -> serde_json::Result<String> {
    // Match Python's JSON text as well as the decoded list.
    let values: Result<Vec<_>, _> = flags.iter().map(serde_json::to_string).collect();
    values.map(|values| format!("[{}]", values.join(", ")))
}

pub(super) fn write_page_token(
    conn: &Connection,
    sid: &str,
    token_hash: &str,
    ip: &str,
    ua: &str,
    env: Option<&str>,
    active_at: Option<i64>,
) -> rusqlite::Result<bool> {
    let updated = conn.execute(
        "UPDATE sessions SET page_token_hash=?1, page_ip=?2, page_ua=?3, \
         reason=CASE WHEN reason=?6 THEN NULL ELSE reason END WHERE sid=?4 \
         AND (?5 IS NULL OR (status IN ('pending','review') AND expires_at>?5))",
        params![token_hash, ip, ua, sid, active_at, RAID_REMOVAL_PENDING],
    )?;
    if updated == 1
        && let Some(env) = env
    {
        conn.execute(
            "INSERT INTO session_meta (sid, env) VALUES (?, ?) ON CONFLICT(sid) DO UPDATE SET env=excluded.env",
            params![sid, env],
        )?;
    }
    Ok(updated == 1)
}

impl Db {
    pub async fn create_session(&self, session: NewSession<'_>) -> Result<(), DbError> {
        self.create_session_with_reason(session, "pending", None).await
    }

    pub(crate) async fn create_raid_removal_session(&self, session: NewSession<'_>) -> Result<(), DbError> {
        self.create_session_with_reason(session, "pending", Some(RAID_REMOVAL_PENDING))
            .await
    }

    pub(crate) async fn create_session_with_reason(
        &self,
        session: NewSession<'_>,
        status: &'static str,
        reason: Option<&'static str>,
    ) -> Result<(), DbError> {
        let sid = session.sid.to_owned();
        let kind = session.kind.to_owned();
        let chat_title = session.chat_title.to_owned();
        let user_name = session.user_name.to_owned();
        let query_id = session.query_id.map(str::to_owned);
        let restore_perms = session.restore_perms.map(str::to_owned);
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO sessions (sid, kind, chat_id, chat_title, user_id, user_name, query_id,\
                  user_chat_id, status, created_at, expires_at, restore_perms, reason)\
                  VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
                params![
                    sid,
                    kind,
                    session.chat_id,
                    chat_title,
                    session.user_id,
                    user_name,
                    query_id,
                    session.user_chat_id,
                    status,
                    session.now,
                    session.expires_at,
                    restore_perms,
                    reason,
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_session(&self, sid: &str) -> Result<Option<Session>, DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            conn.query_row("SELECT * FROM sessions WHERE sid=?", [sid], Session::from_row)
                .optional()
        })
        .await
    }

    pub async fn session_by_page_token(&self, token_hash: &str) -> Result<Option<Session>, DbError> {
        let token_hash = token_hash.to_owned();
        self.call(move |conn| {
            conn.query_row(
                "SELECT * FROM sessions WHERE page_token_hash=?",
                [token_hash],
                Session::from_row,
            )
            .optional()
        })
        .await
    }

    pub async fn active_session(&self, chat_id: i64, user_id: i64) -> Result<Option<Session>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT * FROM sessions WHERE chat_id=? AND user_id=? AND status IN ('pending','review') \
                 ORDER BY created_at DESC LIMIT 1",
                [chat_id, user_id],
                Session::from_row,
            )
            .optional()
        })
        .await
    }

    pub async fn last_session(&self, chat_id: i64, user_id: i64) -> Result<Option<Session>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT * FROM sessions WHERE chat_id=? AND user_id=? ORDER BY created_at DESC, rowid DESC LIMIT 1",
                [chat_id, user_id],
                Session::from_row,
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn has_join_request_for_episode(
        &self,
        chat_id: i64,
        user_id: i64,
        join_window: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM (
                        SELECT kind, status, created_at FROM sessions WHERE chat_id=?1 AND user_id=?2
                        ORDER BY created_at DESC, rowid DESC LIMIT 1
                    ) request
                    WHERE request.kind<>'direct' AND request.status IN ('pending','review','passed','admitted')
                      -- A leave recorded before the request says nothing about this episode; a recorded
                      -- join or departure at or after the request ends its exemption.
                      AND NOT EXISTS (
                        SELECT 1 FROM member_joins WHERE chat_id=?1 AND user_id=?2 AND joined_at>=request.created_at-?3
                      )
                      AND NOT EXISTS (
                        SELECT 1 FROM member_departures WHERE chat_id=?1 AND user_id=?2 AND left_at>=request.created_at-?3
                      )
                )",
                [chat_id, user_id, join_window],
                |row| row.get(0),
            )
        })
        .await
    }

    pub async fn set_prompt(&self, sid: &str, message_id: i64) -> Result<(), DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            conn.execute(
                "UPDATE sessions SET prompt_message_id=?, prompt_at=NULL WHERE sid=?",
                params![message_id, sid],
            )?;
            Ok(())
        })
        .await
    }

    /// Persist a delivered gate prompt, with the start of its availability window.
    pub async fn set_delivered_prompt(&self, sid: &str, message_id: i64, at: i64) -> Result<(), DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            conn.execute(
                "UPDATE sessions SET prompt_message_id=?1, prompt_at=?2 WHERE sid=?3",
                params![message_id, at, sid],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_restore(&self, sid: &str, restore_perms: Option<&str>) -> Result<(), DbError> {
        let sid = sid.to_owned();
        let restore_perms = restore_perms.map(str::to_owned);
        self.call(move |conn| {
            conn.execute(
                "UPDATE sessions SET restore_perms=? WHERE sid=?",
                params![restore_perms, sid],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_user_chat(&self, sid: &str, user_chat_id: i64) -> Result<(), DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            conn.execute(
                "UPDATE sessions SET user_chat_id=?1, \
                 reason=CASE WHEN reason=?3 THEN NULL ELSE reason END WHERE sid=?2",
                params![user_chat_id, sid, RAID_REMOVAL_PENDING],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_page_token(&self, sid: &str, token_hash: &str, ip: &str, ua: &str) -> Result<(), DbError> {
        let sid = sid.to_owned();
        let token_hash = token_hash.to_owned();
        let ip = ip.to_owned();
        let ua: String = ua.chars().take(300).collect();
        self.call(move |conn| {
            write_page_token(conn, &sid, &token_hash, &ip, &ua, None, None)?;
            Ok(())
        })
        .await
    }

    pub async fn bump(&self, sid: &str, column: SessionCounter) -> Result<i64, DbError> {
        let sid = sid.to_owned();
        let sql = match column {
            SessionCounter::Challenges => {
                "UPDATE sessions SET challenges=challenges+1 WHERE sid=? RETURNING challenges"
            }
            SessionCounter::Attempts => "UPDATE sessions SET attempts=attempts+1 WHERE sid=? RETURNING attempts",
            SessionCounter::ReviewRequested => {
                "UPDATE sessions SET review_requested=review_requested+1 WHERE sid=? RETURNING review_requested"
            }
        };
        self.call(move |conn| Ok(conn.query_one(sql, [sid], |row| row.get(0)).optional()?.unwrap_or(0)))
            .await
    }

    /// Move a session only if its current state is allowed. Returns whether a row was updated.
    pub async fn transition(&self, sid: &str, transition: Transition<'_>) -> Result<bool, DbError> {
        Ok(self.transition_with_holdouts(sid, transition, None).await?.0)
    }

    pub(crate) async fn transition_with_holdouts(
        &self,
        sid: &str,
        transition: Transition<'_>,
        native_release: Option<NativeHoldoutRelease>,
    ) -> Result<(bool, Vec<i64>), DbError> {
        if transition.allowed_from.is_empty() {
            return Ok((false, Vec::new()));
        }

        let sid = sid.to_owned();
        let status = transition.to.to_owned();
        let decided_at = transition.now.filter(|_| !ACTIVE.contains(&transition.to));
        let human_at = native_release
            .filter(|release| release.human)
            .map(|release| release.at)
            .or_else(|| {
                transition
                    .reason
                    .filter(|reason| reason.starts_with("admin:"))
                    .and(decided_at)
            });
        let reason = transition.reason.map(str::to_owned);
        let flags = transition.flags.map(encode_flags).transpose()?;
        let allowed: Vec<_> = transition
            .allowed_from
            .iter()
            .map(|status| (*status).to_owned())
            .collect();

        let passed = status == "passed";
        let transition = move |conn: &mut Connection| {
            let sql = format!(
                "UPDATE sessions SET status=?, decided_at=coalesce(?, decided_at), reason=coalesce(?, reason), \
                 flags=coalesce(?, flags), expires_at=coalesce(?, expires_at) WHERE sid=? AND status IN ({}?)",
                "?,".repeat(allowed.len() - 1),
            );
            let assignments = params![status, decided_at, reason, flags, transition.expires_at, sid];
            let params = assignments
                .iter()
                .copied()
                .chain(allowed.iter().map(|status| status as &dyn ToSql));
            let update = |conn: &Connection| -> rusqlite::Result<bool> {
                Ok(conn.execute(&sql, params_from_iter(params))? == 1)
            };
            if !passed {
                return Ok((update(conn)?, Vec::new()));
            }
            let tx = conn.transaction()?;
            let changed = update(&tx)?;
            let reviews = if changed {
                remember_direct_pass(&tx, &sid)?;
                settle_pass_join_rules(&tx, &sid, native_release, human_at)?
            } else {
                Vec::new()
            };
            tx.commit()?;
            Ok((changed, reviews))
        };
        if passed {
            self.change_join_rules(transition).await
        } else {
            self.call(transition).await
        }
    }

    pub async fn due_sessions(&self, now: i64) -> Result<Vec<Session>, DbError> {
        self.call(move |conn| {
            conn.prepare(
                "SELECT * FROM sessions WHERE status IN ('pending','review','profile_ban_pending') AND expires_at<=?",
            )?
            .query_map([now], Session::from_row)?
            .collect()
        })
        .await
    }

    pub(crate) async fn claim_profile_gate(
        &self,
        sid: &str,
        joined: i64,
        now: i64,
        expires: i64,
        reason: &'static str,
    ) -> Result<bool, DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            Ok(conn.execute(
                "UPDATE sessions SET status='profile_ban_pending',created_at=?2,expires_at=?4,reason=?5
                 WHERE sid=?1 AND kind='direct' AND expires_at>?3 AND
                    ((?5='profile_manual' AND status='review' AND reason='profile_review') OR
                     (?5<>'profile_manual' AND status='pending' AND reason IS NULL))",
                params![sid, joined, now, expires, reason],
            )? == 1)
        })
        .await
    }

    pub(crate) async fn resume_profile_gate(
        &self,
        sid: &str,
        now: i64,
        expires: i64,
        redeliver: bool,
    ) -> Result<bool, DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            Ok(conn.execute(
                "UPDATE sessions SET status='pending',created_at=?2,expires_at=?3,reason='profile_ban_unconfirmed',flags=NULL,
                    prompt_message_id=CASE WHEN NOT ?4 THEN prompt_message_id END,
                    prompt_at=CASE WHEN NOT ?4 THEN prompt_at END
                 WHERE sid=?1 AND (status='profile_ban_pending' OR (status='review' AND reason='profile_review'))",
                params![sid, now, expires, redeliver],
            )? == 1)
        })
        .await
    }

    pub async fn bind(&self, digest: &str, kind: &str, sid: &str, now: i64) -> Result<(), DbError> {
        let digest = digest.to_owned();
        let kind = kind.to_owned();
        let sid = sid.to_owned();
        self.call(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO cap_bindings (digest, kind, sid, created_at) VALUES (?,?,?,?)",
                params![digest, kind, sid, now],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn bound_sid(&self, digest: &str, kind: &str) -> Result<Option<String>, DbError> {
        let digest = digest.to_owned();
        let kind = kind.to_owned();
        self.call(move |conn| {
            conn.query_row(
                "SELECT sid FROM cap_bindings WHERE digest=? AND kind=?",
                [digest, kind],
                |row| row.get(0),
            )
            .optional()
        })
        .await
    }

    pub async fn consume_binding(&self, digest: &str, kind: &str, sid: &str) -> Result<bool, DbError> {
        let digest = digest.to_owned();
        let kind = kind.to_owned();
        let sid = sid.to_owned();
        self.call(move |conn| {
            Ok(conn.execute(
                "DELETE FROM cap_bindings WHERE digest=? AND kind=? AND sid=?",
                [digest, kind, sid],
            )? == 1)
        })
        .await
    }
}
