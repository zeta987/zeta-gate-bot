use std::time::Duration;

use rusqlite::{Connection, TransactionBehavior, params};

// Keep this DDL and the restore_perms migration compatible with databases created by the first
// release; tests/fixtures/python-legacy.db is such a database.
const V1: &str = r"
CREATE TABLE IF NOT EXISTS sessions (
    sid TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    chat_title TEXT NOT NULL DEFAULT '',
    user_id INTEGER NOT NULL,
    user_name TEXT NOT NULL DEFAULT '',
    query_id TEXT,
    user_chat_id INTEGER,
    prompt_message_id INTEGER,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    page_token_hash TEXT,
    page_ip TEXT,
    page_ua TEXT,
    challenges INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 0,
    review_requested INTEGER NOT NULL DEFAULT 0,
    decided_at INTEGER,
    reason TEXT,
    flags TEXT
);
CREATE INDEX IF NOT EXISTS ix_sessions_due ON sessions(status, expires_at);
CREATE INDEX IF NOT EXISTS ix_sessions_member ON sessions(chat_id, user_id, status);
CREATE UNIQUE INDEX IF NOT EXISTS ix_sessions_page ON sessions(page_token_hash);

CREATE TABLE IF NOT EXISTS cap_bindings (
    digest TEXT NOT NULL,
    kind TEXT NOT NULL,
    sid TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (digest, kind)
);

CREATE TABLE IF NOT EXISTS members (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    joined_at INTEGER,
    source TEXT,
    username TEXT,
    full_name TEXT,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (chat_id, user_id)
);

CREATE TABLE IF NOT EXISTS usernames (
    username TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS cooldowns (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    until INTEGER NOT NULL,
    PRIMARY KEY (chat_id, user_id)
);

CREATE TABLE IF NOT EXISTS failures (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_failures ON failures(chat_id, user_id, at);

CREATE TABLE IF NOT EXISTS messages (
    chat_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    date INTEGER NOT NULL,
    PRIMARY KEY (chat_id, message_id)
);
CREATE INDEX IF NOT EXISTS ix_messages_user ON messages(chat_id, user_id, date);

CREATE TABLE IF NOT EXISTS service_messages (
    chat_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    date INTEGER NOT NULL,
    PRIMARY KEY (chat_id, message_id)
);

CREATE TABLE IF NOT EXISTS ip_users (
    ip TEXT NOT NULL,
    user_id INTEGER NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (ip, user_id)
);

CREATE TABLE IF NOT EXISTS chats (
    chat_id INTEGER PRIMARY KEY,
    title TEXT,
    first_seen_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bans (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    name TEXT,
    username TEXT,
    banned_at INTEGER NOT NULL,
    by_id INTEGER,
    PRIMARY KEY (chat_id, user_id)
);

CREATE TABLE IF NOT EXISTS kick_prompts (
    id TEXT PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    actor_id INTEGER NOT NULL,
    target_id INTEGER NOT NULL,
    target_message_id INTEGER NOT NULL,
    cooldown_until INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    state TEXT NOT NULL
);
";

const V2: &str = r"
CREATE TABLE IF NOT EXISTS session_ips (
    sid TEXT NOT NULL REFERENCES sessions(sid) ON DELETE CASCADE,
    bucket TEXT NOT NULL,
    stage TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_session_ips_sid ON session_ips(sid);
CREATE INDEX IF NOT EXISTS ix_session_ips_bucket ON session_ips(bucket, stage, at);
CREATE INDEX IF NOT EXISTS ix_session_ips_at ON session_ips(at);

CREATE TABLE IF NOT EXISTS session_meta (
    sid TEXT NOT NULL PRIMARY KEY REFERENCES sessions(sid) ON DELETE CASCADE,
    env TEXT,
    redeems INTEGER NOT NULL DEFAULT 0,
    account_flag TEXT
);

CREATE TABLE IF NOT EXISTS permission_actions (
    id INTEGER PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    payload TEXT NOT NULL,
    due_at INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'pending',
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_permission_actions_due ON permission_actions(status, due_at);

CREATE TABLE IF NOT EXISTS review_prompts (
    chat_id INTEGER NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_review_prompts_chat_at ON review_prompts(chat_id, at);
CREATE INDEX IF NOT EXISTS ix_review_prompts_at ON review_prompts(at);
";

const V3: &str = r"
CREATE TABLE IF NOT EXISTS moderation_mutes (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    case_id INTEGER NOT NULL,
    applied_at INTEGER NOT NULL,
    until_date INTEGER NOT NULL,
    restore TEXT,
    PRIMARY KEY (chat_id,user_id)
);

CREATE TABLE IF NOT EXISTS revisions (
    chat_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    user_id INTEGER,
    sender_chat_id INTEGER,
    date INTEGER NOT NULL,
    edit_date INTEGER,
    digest TEXT NOT NULL,
    dense_len INTEGER NOT NULL,
    destinations TEXT NOT NULL,
    score REAL NOT NULL,
    reasons TEXT NOT NULL,
    excerpt TEXT,
    snapshot TEXT NOT NULL,
    lexicon REAL NOT NULL,
    non_tenured INTEGER NOT NULL,
    PRIMARY KEY (chat_id, message_id, revision)
);
CREATE INDEX IF NOT EXISTS ix_revisions_expiry ON revisions(COALESCE(edit_date,date));
CREATE INDEX IF NOT EXISTS ix_revisions_author ON revisions(
    chat_id, COALESCE(sender_chat_id,user_id), COALESCE(edit_date,date), message_id, revision
);
CREATE INDEX IF NOT EXISTS ix_revisions_campaign ON revisions(chat_id, COALESCE(edit_date,date))
    WHERE non_tenured=1 AND lexicon>=4;
CREATE INDEX IF NOT EXISTS ix_revisions_clean_digest ON revisions(
    chat_id, COALESCE(sender_chat_id,user_id), digest, COALESCE(edit_date,date), message_id
);

CREATE TABLE IF NOT EXISTS member_meta (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    clean_msgs INTEGER NOT NULL DEFAULT 0,
    last_clean_at INTEGER,
    approved INTEGER NOT NULL DEFAULT 0,
    first_seen INTEGER,
    PRIMARY KEY (chat_id,user_id)
);

CREATE TABLE IF NOT EXISTS cases (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    score REAL NOT NULL,
    reasons TEXT NOT NULL,
    action TEXT NOT NULL,
    state TEXT NOT NULL,
    card_chat_id INTEGER,
    card_message_id INTEGER,
    created_at INTEGER NOT NULL,
    decided_by INTEGER,
    decided_at INTEGER
);
CREATE INDEX IF NOT EXISTS ix_cases_user ON cases(chat_id,user_id,created_at);
CREATE INDEX IF NOT EXISTS ix_cases_user_message ON cases(chat_id,user_id,message_id);
CREATE INDEX IF NOT EXISTS ix_cases_expiry ON cases(created_at);

CREATE TABLE IF NOT EXISTS destinations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    value TEXT NOT NULL,
    state TEXT NOT NULL,
    source TEXT NOT NULL,
    hits INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    last_hit_at INTEGER,
    UNIQUE (chat_id,kind,value)
);
CREATE INDEX IF NOT EXISTS ix_destinations_value ON destinations(chat_id,value,state);
CREATE INDEX IF NOT EXISTS ix_destinations_expiry ON destinations(state,created_at,last_hit_at);

CREATE TABLE IF NOT EXISTS fingerprints (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL,
    state TEXT NOT NULL,
    source TEXT NOT NULL,
    grams BLOB NOT NULL,
    dense_len INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_hit_at INTEGER,
    UNIQUE (chat_id,grams)
);
CREATE INDEX IF NOT EXISTS ix_fingerprints_expiry ON fingerprints(state,created_at,last_hit_at);

CREATE TABLE IF NOT EXISTS gram_index (
    chat_id INTEGER NOT NULL,
    gram INTEGER NOT NULL,
    fp_id INTEGER NOT NULL REFERENCES fingerprints(id) ON DELETE CASCADE,
    PRIMARY KEY (chat_id,gram,fp_id)
);
CREATE INDEX IF NOT EXISTS ix_gram_index_fingerprint ON gram_index(fp_id);

CREATE TABLE IF NOT EXISTS labels (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    case_id INTEGER NOT NULL REFERENCES cases(id) ON DELETE CASCADE,
    chat_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    ref_id INTEGER NOT NULL,
    state TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    retracted_at INTEGER,
    actor_id INTEGER,
    admin_actor INTEGER NOT NULL DEFAULT 0,
    UNIQUE (case_id,kind,ref_id)
);
CREATE INDEX IF NOT EXISTS ix_labels_ref ON labels(kind,ref_id,state);
CREATE INDEX IF NOT EXISTS ix_labels_expiry ON labels(created_at);
";

const BODY_REGISTRY: &str = r"
CREATE TABLE body_fingerprints (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL,
    state TEXT NOT NULL,
    source TEXT NOT NULL,
    grams BLOB NOT NULL,
    dense_len INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_hit_at INTEGER,
    retained_confirmation INTEGER NOT NULL DEFAULT 0,
    UNIQUE (chat_id,grams)
);
CREATE INDEX ix_body_fingerprints_expiry ON body_fingerprints(state,created_at,last_hit_at);
CREATE TABLE body_gram_index (
    chat_id INTEGER NOT NULL,
    gram INTEGER NOT NULL,
    fp_id INTEGER NOT NULL REFERENCES body_fingerprints(id) ON DELETE CASCADE,
    PRIMARY KEY (chat_id,gram,fp_id)
);
CREATE INDEX ix_body_gram_index_fingerprint ON body_gram_index(fp_id);
CREATE TABLE body_edit_bans (
    case_id INTEGER PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    fingerprint_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    undone_at INTEGER
);
CREATE INDEX ix_body_edit_bans_user ON body_edit_bans(chat_id,user_id);
CREATE INDEX ix_body_edit_bans_fingerprint ON body_edit_bans(fingerprint_id);
CREATE TABLE body_suspensions (
    chat_id INTEGER NOT NULL,
    fingerprint_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (chat_id,fingerprint_id)
);
CREATE TRIGGER delete_body_records AFTER DELETE ON body_fingerprints
BEGIN
    DELETE FROM body_edit_bans WHERE fingerprint_id=OLD.id;
    DELETE FROM body_suspensions WHERE chat_id=OLD.chat_id AND fingerprint_id=OLD.id;
END;
";

fn install_body_suspension_trigger(conn: &Connection) -> rusqlite::Result<()> {
    let suspend =
        super::registry::body_family_suspension("NEW.chat_id", "NEW.fingerprint_id", "NEW.chat_id", "NEW.undone_at");
    // On rollback, the previous release drops older names and creates its own two-hop trigger.
    // This trigger also remains installed, so both fire for local bans. Their union
    // suspends a superset, which is the safe direction on rollback.
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS suspend_undone_body_edit_ban;
         DROP TRIGGER IF EXISTS suspend_undone_body_edit_ban_family;
         DROP TRIGGER IF EXISTS suspend_undone_body_edit_ban_two_hops;
         DROP TRIGGER IF EXISTS suspend_undone_body_edit_ban_confirmed_bridges;
         CREATE TRIGGER suspend_undone_body_edit_ban_confirmed_bridges
         AFTER UPDATE OF undone_at ON body_edit_bans
         WHEN OLD.undone_at IS NULL AND NEW.undone_at IS NOT NULL AND EXISTS (
             SELECT 1 FROM body_fingerprints WHERE id=NEW.fingerprint_id AND chat_id=NEW.chat_id
         )
         BEGIN {suspend}; END;"
    ))
}

pub(super) fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
        [table, column],
        |row| row.get(0),
    )
}

fn seed_member_history(conn: &Connection) -> rusqlite::Result<()> {
    if !has_column(conn, "member_meta", "first_seen")? {
        conn.execute_batch("ALTER TABLE member_meta ADD COLUMN first_seen INTEGER")?;
    }
    conn.execute(
        "INSERT INTO member_meta(chat_id,user_id,first_seen) \
         SELECT chat_id,user_id,COALESCE(joined_at,unixepoch('now')-8*86400) FROM members WHERE TRUE \
         ON CONFLICT(chat_id,user_id) DO UPDATE SET first_seen=excluded.first_seen \
         WHERE member_meta.first_seen IS NULL",
        [],
    )?;
    Ok(())
}

fn retain_join_rule_exemptions(conn: &Connection) -> rusqlite::Result<()> {
    if !has_column(conn, "member_meta", "join_rule_veteran")? {
        conn.execute_batch("ALTER TABLE member_meta ADD COLUMN join_rule_veteran INTEGER NOT NULL DEFAULT 0")?;
    }
    if !has_column(conn, "member_meta", "passed_direct")? {
        conn.execute_batch(
            "ALTER TABLE member_meta ADD COLUMN passed_direct INTEGER NOT NULL DEFAULT 0;
             INSERT INTO member_meta(chat_id,user_id,passed_direct)
             SELECT DISTINCT chat_id,user_id,1 FROM sessions WHERE kind='direct' AND status='passed'
             ON CONFLICT(chat_id,user_id) DO UPDATE SET passed_direct=1",
        )?;
        if conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='learner_passer_history')",
            [],
            |row| row.get::<_, bool>(0),
        )? {
            conn.execute_batch(
                "INSERT INTO member_meta(chat_id,user_id,passed_direct)
                 SELECT DISTINCT chat_id,user_id,1 FROM learner_passer_history WHERE TRUE
                 ON CONFLICT(chat_id,user_id) DO UPDATE SET passed_direct=1",
            )?;
        }
    }
    Ok(())
}

fn adopt_early_v3_labels(conn: &Connection) -> rusqlite::Result<()> {
    const GROUP_ANONYMOUS_BOT: i64 = 1_087_968_824;
    if has_column(conn, "labels", "admin_actor")? {
        return Ok(());
    }
    conn.execute_batch("ALTER TABLE labels ADD COLUMN admin_actor INTEGER NOT NULL DEFAULT 0")?;
    // Legacy consensus only changed asset state. Explicit confirmation can be carried forward when
    // it names an actual user rather than an anonymous Bot API placeholder or group ID.
    conn.execute(
        "UPDATE labels SET admin_actor=1 WHERE state='confirmed' AND actor_id>0 AND actor_id<>?",
        [GROUP_ANONYMOUS_BOT],
    )?;
    conn.execute(
        "UPDATE labels SET state='provisional' WHERE state='confirmed' AND admin_actor=0",
        [],
    )?;
    for (table, kind) in [("destinations", "destination"), ("fingerprints", "fingerprint")] {
        conn.execute(
            &format!(
                "UPDATE {table} AS asset SET state='provisional' WHERE asset.state='confirmed' AND NOT EXISTS ( \
                   SELECT 1 FROM labels WHERE kind=? AND ref_id=asset.id AND chat_id=asset.chat_id \
                     AND state='confirmed' AND admin_actor=1 AND retracted_at IS NULL \
                 )"
            ),
            params![kind],
        )?;
    }
    Ok(())
}

/// v4 (decision judge): verdict cache and per-day, per-provider call counts.
const V4: &str = r"
CREATE TABLE IF NOT EXISTS judge_cache (
    key TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    verdict TEXT NOT NULL,
    p REAL NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_judge_cache_expiry ON judge_cache(expires_at);

CREATE TABLE IF NOT EXISTS judge_usage (
    day TEXT NOT NULL,
    provider TEXT NOT NULL,
    calls INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day,provider)
);
";

const POST_AND_LEAVE: &str = r"
CREATE TABLE IF NOT EXISTS member_departures (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    left_at INTEGER NOT NULL,
    voluntary INTEGER NOT NULL,
    PRIMARY KEY (chat_id, user_id, left_at)
);
CREATE TABLE IF NOT EXISTS member_joins (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    joined_at INTEGER NOT NULL,
    PRIMARY KEY (chat_id, user_id, joined_at)
);
";

pub(super) fn apply(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    // The legacy schema is identified by its actual columns, independent of user_version.
    tx.execute_batch(V1)?;
    if !has_column(&tx, "sessions", "restore_perms")? {
        tx.execute_batch("ALTER TABLE sessions ADD COLUMN restore_perms TEXT")?;
    }
    if !has_column(&tx, "sessions", "prompt_at")? {
        tx.execute_batch("ALTER TABLE sessions ADD COLUMN prompt_at INTEGER")?;
    }
    if !has_column(&tx, "sessions", "unstarted_timeout_at")? {
        tx.execute_batch("ALTER TABLE sessions ADD COLUMN unstarted_timeout_at INTEGER")?;
    }
    tx.execute_batch(V2)?;
    let needs_member_history = !has_column(&tx, "member_meta", "first_seen")?;
    tx.execute_batch(V3)?;
    if needs_member_history {
        seed_member_history(&tx)?;
    }
    retain_join_rule_exemptions(&tx)?;
    if !has_column(&tx, "bans", "join_rule_id")? {
        tx.execute_batch("ALTER TABLE bans ADD COLUMN join_rule_id INTEGER")?;
    }
    if !has_column(&tx, "bans", "unban_stamp")? {
        tx.execute_batch("ALTER TABLE bans ADD COLUMN unban_stamp INTEGER")?;
    }
    let has_pending_bans: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='join_rule_pending_bans')",
        [],
        |row| row.get(0),
    )?;
    if has_pending_bans && !has_column(&tx, "join_rule_pending_bans", "join_update_id")? {
        tx.execute_batch("ALTER TABLE join_rule_pending_bans ADD COLUMN join_update_id INTEGER")?;
    }
    adopt_early_v3_labels(&tx)?;
    super::registry::adopt_confirmation_provenance(&tx)?;
    super::moderation::adopt_case_revisions(&tx)?;
    let has_body_registry: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='body_fingerprints' AND type='table')",
        [],
        |row| row.get(0),
    )?;
    let body_backfill = if !has_body_registry {
        tx.execute_batch(BODY_REGISTRY)?;
        Some(super::registry::backfill_bodies(&tx)?)
    } else {
        None
    };
    install_body_suspension_trigger(&tx)?;
    if version < 3 {
        tx.pragma_update(None, "user_version", 3)?;
    }
    tx.execute_batch(V4)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS gate_strikes (
            sid TEXT PRIMARY KEY,
            chat_id INTEGER NOT NULL,
            user_id INTEGER NOT NULL,
            at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS gate_strikes_member ON gate_strikes(chat_id,user_id,at);
        CREATE INDEX IF NOT EXISTS sessions_unstarted_timeout ON sessions(unstarted_timeout_at)
            WHERE unstarted_timeout_at IS NOT NULL;
        CREATE TABLE IF NOT EXISTS verification_rejections (
            sid TEXT NOT NULL,
            attempt_key TEXT NOT NULL,
            at INTEGER NOT NULL,
            source TEXT NOT NULL DEFAULT 'provider_solution' CHECK(source IN ('provider_solution','gate_policy')),
            PRIMARY KEY(sid, attempt_key)
        )",
    )?;
    super::raid::migrate(&tx)?;
    tx.execute_batch(POST_AND_LEAVE)?;
    super::probe::migrate(&tx)?;
    super::sweep_state::migrate(&tx)?;
    tx.execute_batch(super::central_kick::SCHEMA)?;
    tx.execute_batch(super::teaching::SCHEMA)?;
    if !has_column(&tx, "kick_teaching_sources", "source_tier")? {
        // Before independent Teach samples, every sub-98% source required an owner anchor.
        tx.execute_batch(
            "ALTER TABLE kick_teaching_sources ADD COLUMN source_tier INTEGER NOT NULL DEFAULT 0
                 CHECK(source_tier IN (0,1,2));
             UPDATE kick_teaching_sources SET source_tier=2 WHERE score>=0.98;",
        )?;
    }
    if !has_column(&tx, "kick_teaching_sources", "rapid_edit")? {
        tx.execute_batch(
            "ALTER TABLE kick_teaching_sources ADD COLUMN rapid_edit INTEGER NOT NULL DEFAULT 0
                 CHECK(rapid_edit IN (0,1));",
        )?;
    }
    if !has_column(&tx, "kick_teaching_sources", "copy_anchor")? {
        tx.execute_batch("ALTER TABLE kick_teaching_sources ADD COLUMN copy_anchor INTEGER")?;
    }
    if !has_column(&tx, "kick_teaching_sources", "copy_score")? {
        tx.execute_batch(
            "ALTER TABLE kick_teaching_sources ADD COLUMN copy_score REAL CHECK(copy_score BETWEEN 0 AND 1)",
        )?;
    }
    tx.execute_batch(super::status::SCHEMA)?;
    if !has_column(&tx, "status_rules", "display_emoji_id")? {
        tx.execute_batch("ALTER TABLE status_rules ADD COLUMN display_emoji_id TEXT")?;
    }
    if !has_column(&tx, "status_evidence", "source")? {
        // Existing pooled evidence has no trustworthy source group.
        tx.execute_batch("ALTER TABLE status_evidence ADD COLUMN source TEXT")?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS status_evidence_source ON status_evidence(source,at) WHERE source IS NOT NULL",
    )?;
    if version < 4 {
        tx.pragma_update(None, "user_version", 4)?;
    }
    tx.commit()?;
    if let Err(error) = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS shared_hits (
            case_id INTEGER NOT NULL,
            source_chat_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            ref_id INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY(case_id,kind,ref_id)
        )",
    ) {
        tracing::warn!(%error, "could not migrate shared confirmation hits");
    }
    if let Some(counts) = body_backfill {
        tracing::info!(
            inserted = counts.inserted,
            labels_copied = counts.labels_copied,
            skipped = counts.skipped,
            "backfilled body fingerprints"
        );
    }
    Ok(())
}
