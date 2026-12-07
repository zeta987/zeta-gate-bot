//! Keep the learner's pass timestamp when core session retention ends before the control window.

use rusqlite::{Connection, Transaction};

const LIVE_PASSES: &str = "
    SELECT s.chat_id,s.user_id,s.created_at,s.decided_at,
        (m.account_flag IS NOT NULL OR CASE
            WHEN s.flags IS NULL THEN 0
            WHEN json_valid(s.flags) THEN json_type(s.flags)<>'array' OR json_array_length(s.flags)<>0
            ELSE 1
        END) AS has_session_risk
    FROM sessions s LEFT JOIN session_meta m USING(sid)
    WHERE s.kind='direct' AND s.status='passed' AND s.decided_at IS NOT NULL";

pub(super) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS learner_passer_history (
             chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, created_at INTEGER NOT NULL,
             decided_at INTEGER NOT NULL, has_session_risk INTEGER NOT NULL,
             PRIMARY KEY(decided_at,chat_id,user_id,created_at)
         ) WITHOUT ROWID;
         CREATE VIEW IF NOT EXISTS learner_passer_sessions AS
             {LIVE_PASSES}
             UNION ALL
             SELECT chat_id,user_id,created_at,decided_at,has_session_risk FROM learner_passer_history;"
    ))
}

pub(super) fn prune(tx: &mut Transaction<'_>, cutoff: i64) -> rusqlite::Result<bool> {
    let migrated: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='learner_passer_history')",
        [],
        |row| row.get(0),
    )?;
    if !migrated {
        return Ok(false);
    }
    let history = tx.savepoint()?;
    history.execute(
        &format!(
            "INSERT INTO learner_passer_history(chat_id,user_id,created_at,decided_at,has_session_risk)
                 {LIVE_PASSES}
                   AND s.created_at<?1 AND s.decided_at>=?1
                   AND (s.unstarted_timeout_at IS NULL OR s.unstarted_timeout_at<?1)
                 ON CONFLICT DO UPDATE SET has_session_risk=max(has_session_risk,excluded.has_session_risk)"
        ),
        [cutoff],
    )?;
    history.execute("DELETE FROM learner_passer_history WHERE decided_at<?1", [cutoff])?;
    history.commit()?;
    Ok(true)
}
