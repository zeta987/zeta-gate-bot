use rusqlite::{Connection, OptionalExtension, Row, params};

use super::sessions::RAID_REMOVAL_PENDING;
use super::{Db, DbError, Session};

const UNSTARTED_DIRECT: &str = "kind='direct' AND status IN ('pending','review')
    AND user_chat_id IS NULL AND page_token_hash IS NULL";

pub(super) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS gate_raids (
            id INTEGER PRIMARY KEY,
            chat_id INTEGER NOT NULL,
            started_at INTEGER NOT NULL,
            ended_at INTEGER,
            manual INTEGER NOT NULL DEFAULT 0,
            trigger TEXT NOT NULL,
            joins INTEGER NOT NULL DEFAULT 0,
            silent_removals INTEGER NOT NULL DEFAULT 0,
            rule_bans INTEGER NOT NULL DEFAULT 0,
            notice_sent INTEGER NOT NULL DEFAULT 0,
            notice_message_id INTEGER,
            notice_attempts INTEGER NOT NULL DEFAULT 0,
            notice_retry_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS gate_raids_chat_end ON gate_raids(chat_id,ended_at);
        CREATE UNIQUE INDEX IF NOT EXISTS gate_raids_active_chat ON gate_raids(chat_id) WHERE ended_at IS NULL;
        CREATE TABLE IF NOT EXISTS gate_raid_joiners (
            raid_id INTEGER NOT NULL REFERENCES gate_raids(id) ON DELETE CASCADE,
            chat_id INTEGER NOT NULL,
            user_id INTEGER NOT NULL,
            at INTEGER NOT NULL,
            PRIMARY KEY(raid_id,user_id)
        );",
    )?;
    if !super::migrate::has_column(conn, "gate_raids", "interim_summary_at")? {
        conn.execute_batch("ALTER TABLE gate_raids ADD COLUMN interim_summary_at INTEGER;")?;
    }
    Ok(())
}

pub(super) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    let cutoff = now.saturating_sub(30 * 86_400);
    conn.execute("DELETE FROM gate_raids WHERE ended_at<?", [cutoff])?;
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Raid {
    pub id: i64,
    pub chat_id: i64,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub manual: bool,
    pub trigger: String,
    pub joins: i64,
    pub silent_removals: i64,
    pub rule_bans: i64,
    pub notice_sent: bool,
    pub notice_message_id: Option<i64>,
}

impl Raid {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            chat_id: row.get("chat_id")?,
            started_at: row.get("started_at")?,
            ended_at: row.get("ended_at")?,
            manual: row.get("manual")?,
            trigger: row.get("trigger")?,
            joins: row.get("joins")?,
            silent_removals: row.get("silent_removals")?,
            rule_bans: row.get("rule_bans")?,
            notice_sent: row.get("notice_sent")?,
            notice_message_id: row.get("notice_message_id")?,
        })
    }
}

fn record_joiner(
    conn: &Connection,
    raid: i64,
    chat: i64,
    user: i64,
    now: i64,
    in_flight: bool,
) -> rusqlite::Result<()> {
    let new = conn.execute(
        "INSERT OR IGNORE INTO gate_raid_joiners(raid_id,chat_id,user_id,at) VALUES (?1,?2,?3,?4)",
        params![raid, chat, user, now],
    )?;
    if new == 0 {
        conn.execute(
            "UPDATE gate_raid_joiners SET at=?3 WHERE raid_id=?1 AND user_id=?2",
            params![raid, user, now],
        )?;
    }
    if new == 1 || !in_flight {
        conn.execute("UPDATE gate_raids SET joins=joins+1 WHERE id=?", [raid])?;
    }
    Ok(())
}

impl Db {
    pub(crate) async fn raid_overlaps(&self, chat_id: i64, start: i64, end: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM gate_raids WHERE chat_id=?1 AND started_at<=?3
                 AND (ended_at IS NULL OR ended_at>=?2))",
                [chat_id, start, end],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn active_raid(&self, chat_id: i64) -> Result<Option<Raid>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT * FROM gate_raids WHERE chat_id=? AND ended_at IS NULL",
                [chat_id],
                Raid::from_row,
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn active_raids(&self) -> Result<Vec<Raid>, DbError> {
        self.call(|conn| {
            conn.prepare("SELECT * FROM gate_raids WHERE ended_at IS NULL ORDER BY chat_id")?
                .query_map([], Raid::from_row)?
                .collect()
        })
        .await
    }

    pub(crate) async fn due_raid_interim_summary(&self, raid: &Raid, cutoff: i64) -> Result<Option<Raid>, DbError> {
        let (id, started_at) = (raid.id, raid.started_at);
        self.call(move |conn| {
            conn.query_row(
                "SELECT * FROM gate_raids WHERE id=?1 AND started_at=?2 AND ended_at IS NULL
                 AND manual AND rule_bans>0 AND coalesce(interim_summary_at,started_at)<=?3",
                params![id, started_at, cutoff],
                Raid::from_row,
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn record_raid_interim_summary(&self, raid: &Raid, now: i64) -> Result<(), DbError> {
        let (id, started_at) = (raid.id, raid.started_at);
        self.call(move |conn| {
            conn.execute(
                "UPDATE gate_raids SET interim_summary_at=?3 WHERE id=?1 AND started_at=?2 AND ended_at IS NULL",
                params![id, started_at, now],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn open_raid(
        &self,
        chat_id: i64,
        now: i64,
        trigger: &'static str,
        joiner: Option<i64>,
    ) -> Result<Raid, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let mut raid = tx.query_row(
                "INSERT INTO gate_raids(chat_id,started_at,manual,trigger) VALUES (?1,?2,?3,?4) RETURNING *",
                params![chat_id, now, trigger == "manual", trigger],
                Raid::from_row,
            )?;
            if let Some(user) = joiner {
                record_joiner(&tx, raid.id, chat_id, user, now, false)?;
                raid.joins = 1;
            }
            tx.commit()?;
            Ok(raid)
        })
        .await
    }

    pub(crate) async fn hold_raid(&self, id: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute("UPDATE gate_raids SET manual=1 WHERE id=? AND ended_at IS NULL", [id])?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn close_raid(&self, raid: &Raid, now: i64, automatic: bool) -> Result<Option<Raid>, DbError> {
        let (id, start) = (raid.id, raid.started_at);
        self.call(move |conn| {
            conn.query_row(
                &format!(
                    "UPDATE gate_raids SET ended_at=MAX(?3,started_at) WHERE id=?1 AND ended_at IS NULL AND (
                       NOT ?4 OR (NOT manual AND NOT EXISTS (
                         SELECT 1 FROM sessions WHERE sessions.chat_id=gate_raids.chat_id AND {UNSTARTED_DIRECT}
                           AND created_at<=?2 AND reason IS NOT '{RAID_REMOVAL_PENDING}'
                       ))
                    ) RETURNING *"
                ),
                params![id, start, now, automatic],
                Raid::from_row,
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn record_raid_join(&self, raid_id: i64, chat: i64, user: i64, now: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            record_joiner(&tx, raid_id, chat, user, now, false)?;
            tx.commit()
        })
        .await
    }

    pub(crate) async fn raid_direct_sessions(&self, raid: &Raid) -> Result<Vec<Session>, DbError> {
        let (chat, start) = (raid.chat_id, raid.started_at);
        self.call(move |conn| {
            conn.prepare(&format!(
                "SELECT * FROM sessions WHERE chat_id=?1 AND {UNSTARTED_DIRECT}
                 AND (created_at<=?2 OR reason='{RAID_REMOVAL_PENDING}')"
            ))?
            .query_map([chat, start], Session::from_row)?
            .collect()
        })
        .await
    }

    pub(crate) async fn mark_raid_removal_pending(&self, session: &Session) -> Result<(), DbError> {
        let sid = session.sid.clone();
        self.call(move |conn| {
            conn.execute(
                &format!("UPDATE sessions SET reason=?2 WHERE sid=?1 AND {UNSTARTED_DIRECT}"),
                params![sid, RAID_REMOVAL_PENDING],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn record_raid_removal(
        &self,
        raid: &Raid,
        user: i64,
        session: Option<(&Session, i64)>,
    ) -> Result<(), DbError> {
        let (id, chat) = (raid.id, raid.chat_id);
        let session = session.map(|(session, now)| (session.sid.clone(), now));
        self.call(move |conn| {
            let tx = conn.transaction()?;
            if let Some((sid, at)) = session {
                tx.execute(
                    &format!(
                        "UPDATE sessions SET status='cancelled',decided_at=?2,reason='raid'
                         WHERE sid=?1 AND {UNSTARTED_DIRECT}"
                    ),
                    params![sid, at],
                )?;
                record_joiner(&tx, id, chat, user, at, true)?;
            }
            tx.execute(
                "UPDATE gate_raids SET silent_removals=silent_removals+1 WHERE id=?",
                [id],
            )?;
            tx.commit()
        })
        .await
    }

    pub(crate) async fn claim_raid_notice(&self, id: i64, now: i64) -> Result<Option<i64>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "UPDATE gate_raids SET notice_attempts=notice_attempts+1,notice_retry_at=NULL
                 WHERE id=?1 AND ended_at IS NULL AND NOT notice_sent AND (
                     notice_attempts=0 OR (notice_attempts=1 AND notice_retry_at<=?2)
                 ) RETURNING notice_attempts",
                [id, now],
                |row| row.get(0),
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn finish_raid_notice(
        &self,
        id: i64,
        message: Option<i64>,
        retry_at: Option<i64>,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE gate_raids SET notice_sent=?2 IS NOT NULL,notice_message_id=?2,notice_retry_at=?3 WHERE id=?1",
                params![id, message, retry_at],
            )?;
            Ok(())
        })
        .await
    }
}
