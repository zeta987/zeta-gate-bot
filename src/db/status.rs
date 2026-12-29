//! Pool-scoped status emoji. A member's latest event is shared across the pool.

use rusqlite::{Connection, OptionalExtension, params};

use super::{Db, DbError};
use crate::config::{ModerationMode, Settings};
use crate::learner_features::hashed;
use crate::status::{StatusRule, valid_id};
use crate::teaching::Scope;

const WINDOW: i64 = 30 * 86400;
const MIN_OTHERS: i64 = 3;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS status_rules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope TEXT NOT NULL,
    emoji TEXT NOT NULL,
    explicit INTEGER NOT NULL,
    display_emoji_id TEXT,
    UNIQUE(scope,emoji)
);
CREATE TABLE IF NOT EXISTS status_pack_members (
    rule_id INTEGER NOT NULL REFERENCES status_rules(id) ON DELETE CASCADE,
    emoji TEXT NOT NULL,
    PRIMARY KEY(rule_id,emoji)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS status_pack_emoji ON status_pack_members(emoji);
CREATE TABLE IF NOT EXISTS status_evidence (
    scope TEXT NOT NULL,
    account TEXT NOT NULL,
    rule_id INTEGER REFERENCES status_rules(id) ON DELETE SET NULL,
    at INTEGER NOT NULL,
    source TEXT,
    PRIMARY KEY(scope,account)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS status_evidence_rule ON status_evidence(rule_id,at);
CREATE INDEX IF NOT EXISTS status_evidence_age ON status_evidence(at);
CREATE TABLE IF NOT EXISTS status_withdrawals (
    scope TEXT NOT NULL,
    emoji TEXT NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY(scope,emoji)
) WITHOUT ROWID;
";

pub(super) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    let cutoff = now.saturating_sub(WINDOW);
    conn.execute("DELETE FROM status_evidence WHERE at<=?", [cutoff])?;
    conn.execute("DELETE FROM status_withdrawals WHERE at<=?", [cutoff])?;
    conn.execute(
        "DELETE FROM status_rules WHERE explicit=0
         AND NOT EXISTS(SELECT 1 FROM status_evidence WHERE rule_id=status_rules.id)",
        [],
    )?;
    Ok(())
}

fn emoji_hash(key: &[u8], pool: &str, id: &str) -> String {
    hashed(key, b"status-emoji-v1", &format!("{pool}:{id}"))
}

pub(super) fn account_hash(key: &[u8], pool: &str, user: i64) -> String {
    hashed(key, b"status-account-v1", &format!("{pool}:{user}"))
}

fn source_hash(key: &[u8], chat: i64, user: i64) -> String {
    hashed(key, b"status-source-v1", &format!("{chat}:{user}"))
}

pub(super) fn has_source(conn: &Connection, key: &[u8], chat: i64, user: i64, now: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM status_evidence e JOIN status_rules r ON r.id=e.rule_id AND r.scope=e.scope
         WHERE e.source=? AND e.at>? AND e.at<=?)",
        params![source_hash(key, chat, user), now.saturating_sub(WINDOW), now],
        |r| r.get(0),
    )
}

// The HMAC remains the identity. A fresh observation can restore the original
// display id on a legacy rule without replacing it or demoting an owner rule.
const SAVE_RULE: &str = "INSERT INTO status_rules(scope,emoji,explicit,display_emoji_id) VALUES(?,?,?,?)
    ON CONFLICT(scope,emoji) DO UPDATE SET explicit=max(status_rules.explicit,excluded.explicit),
        display_emoji_id=excluded.display_emoji_id RETURNING id";

/// The owner holds the teaching writer across authorization and this change.
pub(crate) async fn teach(
    db: &Db,
    scope: &Scope,
    command: i64,
    emoji: &str,
    pack: &[String],
    now: i64,
) -> Result<i64, DbError> {
    if !valid_id(emoji) {
        return Err(rusqlite::Error::InvalidQuery.into());
    }
    let (admin, pool) = (scope.admin, scope.key());
    let key = db.teaching_key(scope, now).await?;
    let pack: Vec<_> = pack
        .iter()
        .filter(|id| id.as_str() != emoji && valid_id(id))
        .map(|id| emoji_hash(&key, &pool, id))
        .collect();
    let digest = emoji_hash(&key, &pool, emoji);
    let emoji = emoji.to_owned();
    db.call(move |conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO teaching_commands(admin,command_id) VALUES(?,?)",
            [admin, command],
        )?;
        let id = tx.query_row(SAVE_RULE, params![pool, digest, true, emoji], |r| r.get::<_, i64>(0))?;
        if !pack.is_empty() {
            tx.execute("DELETE FROM status_pack_members WHERE rule_id=?", [id])?;
            let mut insert =
                tx.prepare_cached("INSERT INTO status_pack_members(rule_id,emoji) VALUES(?,?) ON CONFLICT DO NOTHING")?;
            for member in pack {
                insert.execute(params![id, member])?;
            }
        }
        tx.commit()?;
        Ok(id)
    })
    .await
}

/// Deleting the row retires its id permanently. Delayed observations from before
/// the withdrawal must not count towards any replacement rule for this emoji.
pub(crate) async fn remove(db: &Db, scope: &Scope, command: i64, rule: i64, now: i64) -> Result<bool, DbError> {
    let (admin, pool) = (scope.admin, scope.key());
    db.call(move |conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO teaching_commands(admin,command_id) VALUES(?,?)",
            [admin, command],
        )?;
        tx.execute(
            "INSERT INTO status_withdrawals(scope,emoji,at)
             SELECT scope,emoji,? FROM status_rules WHERE scope=? AND id=?
             ON CONFLICT(scope,emoji) DO UPDATE SET at=max(at,excluded.at)",
            params![now, pool, rule],
        )?;
        let removed = tx.execute("DELETE FROM status_rules WHERE scope=? AND id=?", params![pool, rule])?;
        tx.commit()?;
        Ok(removed != 0)
    })
    .await
}

pub(crate) async fn list(db: &Db, scope: &Scope, now: i64) -> Result<Vec<StatusRule>, DbError> {
    let (admin, pool) = (scope.admin, scope.key());
    db.call(move |conn| {
        let key = conn
            .query_row(
                "SELECT secret FROM learner_feature_chat_keys WHERE chat_id=?",
                [admin],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        conn.prepare_cached(
            "SELECT r.id,r.explicit,count(e.account),r.emoji,r.display_emoji_id FROM status_rules r
             LEFT JOIN status_evidence e ON e.rule_id=r.id AND e.at>? AND e.at<=?
             WHERE r.scope=? GROUP BY r.id HAVING r.explicit OR count(e.account)>0 ORDER BY r.id DESC",
        )?
        .query_map(params![now.saturating_sub(WINDOW), now, pool], |r| {
            let digest = r.get_ref(3)?.as_str().ok();
            let emoji_id = r.get_ref(4)?.as_str().ok().filter(|id| {
                valid_id(id)
                    && key
                        .as_deref()
                        .zip(digest)
                        .is_some_and(|(key, digest)| emoji_hash(key, &pool, id) == digest)
            });
            Ok(StatusRule {
                id: r.get(0)?,
                explicit: r.get(1)?,
                count: r.get::<_, u32>(2)? as usize,
                emoji_id: emoji_id.map(str::to_owned),
            })
        })?
        .collect()
    })
    .await
}

pub(crate) fn scanning(settings: &Settings, chat: i64) -> Option<Scope> {
    if !settings.account_scan
        || !matches!(
            settings.moderation_mode_for(chat),
            ModerationMode::Enforce | ModerationMode::Confirmed
        )
    {
        return None;
    }
    Scope::source(settings, chat)
}

/// Context only. Pack membership is never consulted by the enforcement query.
pub(crate) async fn same_pack(db: &Db, settings: &Settings, chat: i64, emoji: &str, now: i64) -> Result<bool, DbError> {
    let Some(scope) = scanning(settings, chat).filter(|_| valid_id(emoji)) else {
        return Ok(false);
    };
    let pool = scope.key();
    let emoji = emoji_hash(&db.teaching_key(&scope, now).await?, &pool, emoji);
    db.call(move |conn| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM status_pack_members p JOIN status_rules r ON r.id=p.rule_id
             WHERE p.emoji=? AND r.scope=? AND r.explicit)",
            params![emoji, pool],
            |r| r.get(0),
        )
    })
    .await
}

pub(crate) async fn record(
    db: &Db,
    settings: &Settings,
    chat: i64,
    user: i64,
    emoji: &str,
    event_at: i64,
    at: i64,
) -> Result<(), DbError> {
    let Some(scope) = scanning(settings, chat).filter(|_| user > 0 && valid_id(emoji)) else {
        return Ok(());
    };
    observe(db, Some(scope), chat, user, Some((emoji, event_at)), at, false).await
}

pub(crate) async fn revoke(db: &Db, settings: &Settings, chat: i64, user: i64, at: i64) -> Result<(), DbError> {
    // Keep releases even while scanning is disabled, before enforcement can resume.
    if user <= 0 || chat >= 0 {
        return Ok(());
    }
    let scope = Scope::configured(settings).filter(|s| s.chats.contains(&chat));
    observe(
        db,
        scope,
        chat,
        user,
        None,
        at,
        crate::kick_history::enabled(settings, chat),
    )
    .await
}

async fn observe(
    db: &Db,
    scope: Option<Scope>,
    chat: i64,
    user: i64,
    emoji: Option<(&str, i64)>,
    at: i64,
    teaching_enabled: bool,
) -> Result<(), DbError> {
    let emoji = emoji.map(|(id, event_at)| (id.to_owned(), event_at));
    let guard = db.teaching_guard.clone().write_owned().await;
    let mut cache = if emoji.is_none() {
        Some(db.teaching_cache.clone().lock_owned().await)
    } else {
        None
    };
    db.call(move |conn| {
        let _guard = guard;
        let tx = conn.transaction()?;
        if let Some(cache) = &mut cache
            && super::teaching::revoke_kick(&tx, chat, user, at, teaching_enabled)?
        {
            // The original teaching pool may no longer be configured.
            cache.clear();
        }
        let Some(scope) = scope else {
            return tx.commit();
        };
        let pool = scope.key();
        let key = super::learner_features::ensure_chat_key(&tx, scope.admin, at)?;
        let account = account_hash(&key, &pool, user);
        let rule = if let Some((emoji, event_at)) = emoji {
            let digest = emoji_hash(&key, &pool, &emoji);
            // Telegram redeliveries have the same event date but may execute
            // much later. Order by event date and retain the actual action time.
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM status_withdrawals WHERE scope=?1 AND emoji=?2 AND at>=?3)
                     OR EXISTS(SELECT 1 FROM status_evidence WHERE scope=?1 AND account=?4 AND at>=?3)",
                params![pool, digest, event_at, account],
                |r| r.get::<_, bool>(0),
            )? {
                return Ok(());
            }
            Some(tx.query_row(SAVE_RULE, params![pool, digest, false, emoji], |r| r.get::<_, i64>(0))?)
        } else {
            None
        };
        let source = if rule.is_some() {
            let key = super::learner_features::ensure_chat_key(&tx, chat, at)?;
            Some(source_hash(&key, chat, user))
        } else {
            None
        };
        // A release wins ties even when the corresponding removal arrives first.
        let accepted = tx.execute(
            "INSERT INTO status_evidence(scope,account,rule_id,at,source) VALUES(?,?,?,?,?)
             ON CONFLICT(scope,account) DO UPDATE SET at=excluded.at,rule_id=excluded.rule_id,source=excluded.source
             WHERE excluded.at>=at",
            params![pool, account, rule, at, source],
        )?;
        // Roll back the display id too if the action predates a newer observation.
        if rule.is_some() && accepted == 0 {
            return Ok(());
        }
        tx.commit()
    })
    .await
}

pub(crate) async fn enabled(db: &Db, settings: &Settings, chat: i64, now: i64) -> Result<bool, DbError> {
    Ok(matching(db, settings, chat, None, now).await?.is_some())
}

/// Enforcement keeps the teaching read guard from this final check through the action.
pub(crate) async fn active_rule(
    db: &Db,
    settings: &Settings,
    chat: i64,
    user: i64,
    emoji: &str,
    now: i64,
) -> Result<Option<i64>, DbError> {
    Ok(matching(db, settings, chat, Some((user, emoji)), now)
        .await?
        .map(|(id, _)| id))
}

/// Revalidate the exact rule captured with a profile. Never create a key from a historical read.
pub(crate) fn rule_active_by_id(
    conn: &Connection,
    settings: &Settings,
    chat: i64,
    rule: i64,
    exclude_user: Option<i64>,
    now: i64,
) -> rusqlite::Result<bool> {
    let Some(scope) = scanning(settings, chat) else {
        return Ok(false);
    };
    if rule <= 0 || exclude_user.is_some_and(|user| user <= 0) {
        return Ok(false);
    }
    let Some(key) = super::learner_features::chat_key(conn, scope.admin)? else {
        return Ok(false);
    };
    let pool = scope.key();
    let account = exclude_user.map(|user| account_hash(&key, &pool, user));
    let verified = conn
        .prepare_cached(
            "SELECT r.emoji,r.display_emoji_id FROM status_rules r
         WHERE r.scope=?1 AND r.id=?2 AND (r.explicit=1 OR (SELECT count(*) FROM status_evidence
             WHERE scope=?1 AND rule_id=r.id AND at>?3 AND at<=?4 AND account IS NOT ?5)>=?6)",
        )?
        .query_row(
            params![pool, rule, now.saturating_sub(WINDOW), now, account, MIN_OTHERS],
            |row| {
                let digest = row.get_ref(0)?.as_str().ok();
                let display = row.get_ref(1)?.as_str().ok();
                Ok(display
                    .zip(digest)
                    .is_some_and(|(id, digest)| valid_id(id) && emoji_hash(&key, &pool, id) == digest))
            },
        )
        .optional()?;
    Ok(verified.unwrap_or(false))
}

/// The owner must have taught this exact status, even if it was also learned.
pub(crate) async fn explicit_rule(
    db: &Db,
    settings: &Settings,
    chat: i64,
    user: i64,
    emoji: &str,
    now: i64,
) -> Result<Option<i64>, DbError> {
    Ok(matching(db, settings, chat, Some((user, emoji)), now)
        .await?
        .and_then(|(id, explicit)| explicit.then_some(id)))
}

async fn matching(
    db: &Db,
    settings: &Settings,
    chat: i64,
    target: Option<(i64, &str)>,
    now: i64,
) -> Result<Option<(i64, bool)>, DbError> {
    let Some(scope) = scanning(settings, chat) else {
        return Ok(None);
    };
    let pool = scope.key();
    let (emoji, account) = if let Some((user, id)) = target {
        if user <= 0 || !valid_id(id) {
            return Ok(None);
        }
        let key = db.teaching_key(&scope, now).await?;
        (Some(emoji_hash(&key, &pool, id)), Some(account_hash(&key, &pool, user)))
    } else {
        (None, None)
    };
    db.call(move |conn| {
        conn.prepare_cached(
            "SELECT r.id,r.explicit FROM status_rules r WHERE r.scope=?1 AND (?2 IS NULL OR r.emoji=?2)
             AND (r.explicit OR (SELECT count(*) FROM status_evidence
                 WHERE rule_id=r.id AND at>?3 AND at<=?4 AND account IS NOT ?5)>=?6)
             LIMIT 1",
        )?
        .query_row(
            params![pool, emoji, now.saturating_sub(WINDOW), now, account, MIN_OTHERS],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: i64 = -100111;
    const B: i64 = -100222;
    const OUTSIDE: i64 = -100333;
    const ID: &str = "1234567890123456789";

    fn settings() -> Settings {
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222,-100333"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
            ("MODERATION_MODE", "enforce"),
        ])
        .unwrap()
    }

    #[tokio::test]
    async fn native_release_requires_current_evidence_from_that_chat_even_after_the_job_expires() {
        let db = Db::open(":memory:").await.unwrap();
        let s = settings();
        let scope = Scope::configured(&s).unwrap();
        db.begin_kick_teaching(&scope, A, 42, 100).await.unwrap().unwrap();
        record(&db, &s, A, 42, ID, 100, 100).await.unwrap();
        db.prune(221).await.unwrap();
        assert!(db.has_kick_teaching(A, 42, 221).await.unwrap());
        assert!(!db.has_kick_teaching(B, 42, 221).await.unwrap());
        assert!(!db.has_kick_teaching(A, 43, 221).await.unwrap());
        assert!(!db.has_kick_teaching(A, 42, 100 + WINDOW).await.unwrap());
        db.call(|conn| {
            let (source, account): (String, String) =
                conn.query_row("SELECT source,account FROM status_evidence", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            assert_eq!(source.len(), 32);
            assert_ne!(source, account);
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM learner_feature_chat_keys WHERE chat_id=?",
                    [B],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
        record(&db, &s, B, 42, ID, 222, 222).await.unwrap();
        assert!(!db.has_kick_teaching(B, 42, 221).await.unwrap());
        assert!(!db.has_kick_teaching(A, 42, 222).await.unwrap());
        assert!(db.has_kick_teaching(B, 42, 222).await.unwrap());
        revoke(&db, &s, B, 42, 223).await.unwrap();
        assert!(!db.has_kick_teaching(B, 42, 223).await.unwrap());
        record(&db, &s, A, 42, ID, 224, 224).await.unwrap();
        let rule = list(&db, &scope, 224).await.unwrap()[0].id;
        assert!(remove(&db, &scope, 11, rule, 225).await.unwrap());
        assert!(!db.has_kick_teaching(A, 42, 225).await.unwrap());
    }

    #[test]
    fn upgrading_prior_pooled_evidence_never_guesses_its_source() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE status_evidence (
                scope TEXT NOT NULL,account TEXT NOT NULL,rule_id INTEGER,at INTEGER NOT NULL,
                PRIMARY KEY(scope,account)
             ) WITHOUT ROWID;
             INSERT INTO status_evidence VALUES('pool','subject',1,100);",
        )
        .unwrap();
        for _ in 0..2 {
            crate::db::migrate::apply(&mut conn).unwrap();
            let source: Option<String> = conn
                .query_row("SELECT source FROM status_evidence", [], |r| r.get(0))
                .unwrap();
            assert!(source.is_none());
        }
    }

    #[tokio::test]
    async fn legacy_rules_gain_a_display_id_only_on_a_matching_new_teach_or_observation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("legacy-status.db");
        let settings = settings();
        let scope = Scope::configured(&settings).unwrap();
        let pool = scope.key();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE status_rules (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL, emoji TEXT NOT NULL,
                    explicit INTEGER NOT NULL, UNIQUE(scope,emoji)
                 );
                 CREATE TABLE learner_feature_chat_keys (
                    chat_id INTEGER PRIMARY KEY,secret BLOB NOT NULL CHECK(length(secret)=32),created_at INTEGER NOT NULL
                 );",
            ).unwrap();
            let key = crate::db::learner_features::ensure_chat_key(&conn, scope.admin, 99).unwrap();
            for (rule, id) in [(17, ID), (18, "321")] {
                conn.execute(
                    "INSERT INTO status_rules(id,scope,emoji,explicit) VALUES(?,?,?,1)",
                    params![rule, pool, emoji_hash(&key, &pool, id)],
                )
                .unwrap();
            }
        }
        let db = Db::open(&path).await.unwrap();
        let legacy = list(&db, &scope, 100).await.unwrap();
        assert_eq!(legacy.len(), 2);
        assert!(legacy.iter().all(|rule| rule.emoji_id.is_none()));
        assert_eq!(active_rule(&db, &settings, A, 42, ID, 100).await.unwrap(), Some(17));
        db.call(|conn| {
            assert!(!rule_active_by_id(conn, &self::settings(), A, 17, Some(42), 100)?);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(teach(&db, &scope, 1, ID, &["321".into()], 101).await.unwrap(), 17);
        db.call(|conn| {
            let tx = conn.transaction()?;
            assert!(rule_active_by_id(&tx, &self::settings(), A, 17, Some(42), 101)?);
            tx.execute("UPDATE status_rules SET display_emoji_id='321' WHERE id=17", [])?;
            assert!(!rule_active_by_id(&tx, &self::settings(), A, 17, Some(42), 101)?);
            tx.rollback()
        })
        .await
        .unwrap();
        let taught = list(&db, &scope, 101).await.unwrap();
        assert_eq!(taught[1].emoji_id.as_deref(), Some(ID));
        assert_eq!(taught[0].emoji_id, None);
        revoke(&db, &settings, B, 42, 102).await.unwrap();
        record(&db, &settings, A, 42, "321", 101, 103).await.unwrap();
        record(&db, &settings, A, 42, "321", 103, 101).await.unwrap();
        assert_eq!(list(&db, &scope, 103).await.unwrap()[0].emoji_id, None);
        record(&db, &settings, B, 42, "321", 104, 105).await.unwrap();
        db.close().await.unwrap();
        let db = Db::open(&path).await.unwrap();
        let restored = list(&db, &scope, 106).await.unwrap();
        assert_eq!(
            restored[0],
            StatusRule {
                id: 18,
                explicit: true,
                count: 1,
                emoji_id: Some("321".into())
            }
        );
        assert_eq!(restored[1], taught[1]);
    }

    #[tokio::test]
    async fn a_wrong_or_malformed_display_id_cannot_change_matching_or_leak_into_the_list() {
        let db = Db::open(":memory:").await.unwrap();
        let s = settings();
        let scope = Scope::configured(&s).unwrap();
        let id = teach(&db, &scope, 1, ID, &[], 100).await.unwrap();
        for invalid in ["456", "0012", "bad"] {
            db.call(move |conn| {
                conn.execute("UPDATE status_rules SET display_emoji_id=?", [invalid])?;
                Ok(())
            })
            .await
            .unwrap();
            assert_eq!(list(&db, &scope, 100).await.unwrap()[0].emoji_id, None);
            assert_eq!(active_rule(&db, &s, A, 42, ID, 100).await.unwrap(), Some(id));
            assert_eq!(active_rule(&db, &s, B, 42, invalid, 100).await.unwrap(), None);
        }
        let mut other = scope.clone();
        other.chats.push(OUTSIDE);
        let other_pool = other.key();
        db.call(move |conn| {
            conn.execute(
                "UPDATE status_rules SET scope=?,display_emoji_id=?",
                params![other_pool, ID],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(list(&db, &scope, 100).await.unwrap().is_empty());
        assert_eq!(list(&db, &other, 100).await.unwrap()[0].emoji_id, None);
    }

    #[tokio::test]
    async fn pack_snapshots_are_scoped_references_only_and_follow_their_rule() {
        let db = Db::open(":memory:").await.unwrap();
        let s = settings();
        let scope = Scope::configured(&s).unwrap();
        let pack = [ID.into(), "123".into(), "123".into(), "bad".into()];
        let id = teach(&db, &scope, 1, ID, &pack, 100).await.unwrap();
        assert_eq!(list(&db, &scope, 100).await.unwrap()[0].emoji_id.as_deref(), Some(ID));
        db.call(|conn| {
            let stored: String = conn.query_row("SELECT emoji FROM status_pack_members", [], |r| r.get(0))?;
            assert_eq!(stored.len(), 32);
            assert_ne!(stored, "123");
            Ok(())
        })
        .await
        .unwrap();
        assert!(!same_pack(&db, &s, A, ID, 100).await.unwrap());
        assert!(same_pack(&db, &s, B, "123", 100).await.unwrap());
        assert!(!same_pack(&db, &s, OUTSIDE, "123", 100).await.unwrap());
        assert!(!same_pack(&db, &s, B, "456", 100).await.unwrap());
        assert_eq!(active_rule(&db, &s, B, 42, "123", 100).await.unwrap(), None);
        assert_eq!(teach(&db, &scope, 2, ID, &[], 101).await.unwrap(), id);
        assert!(same_pack(&db, &s, B, "123", 101).await.unwrap());
        assert_eq!(teach(&db, &scope, 3, ID, &["456".into()], 102).await.unwrap(), id);
        assert!(!same_pack(&db, &s, B, "123", 102).await.unwrap());
        assert!(same_pack(&db, &s, B, "456", 102).await.unwrap());
        assert!(remove(&db, &scope, 4, id, 103).await.unwrap());
        assert!(!same_pack(&db, &s, B, "456", 103).await.unwrap());
        db.call(|conn| {
            assert_eq!(
                conn.query_row("SELECT count(display_emoji_id) FROM status_rules", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
            assert_eq!(
                conn.query_row("SELECT count(*) FROM status_pack_members", [], |r| r.get::<_, i64>(0))?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn retain_releases_but_do_not_scan_or_learn_while_disabled() {
        let db = Db::open(":memory:").await.unwrap();
        let mut s = settings();
        for user in 1..=3 {
            record(&db, &s, A, user, ID, 100, 100).await.unwrap();
        }
        for (scan, mode) in [
            (true, ModerationMode::Shadow),
            (true, ModerationMode::Off),
            (false, ModerationMode::Enforce),
        ] {
            s.account_scan = scan;
            s.moderation_mode = mode;
            assert!(!enabled(&db, &s, A, 101).await.unwrap());
            assert_eq!(active_rule(&db, &s, B, 4, ID, 101).await.unwrap(), None);
            record(&db, &s, A, 4, ID, 101, 101).await.unwrap();
        }
        revoke(&db, &s, B, 1, 102).await.unwrap();
        s.account_scan = true;
        s.moderation_mode = ModerationMode::Confirmed;
        assert!(!enabled(&db, &s, A, 102).await.unwrap());
        record(&db, &s, A, 4, ID, 103, 103).await.unwrap();
        assert!(enabled(&db, &s, B, 103).await.unwrap());
    }

    #[tokio::test]
    async fn learned_matches_require_three_other_current_accounts_in_the_pool() {
        let db = Db::open(":memory:").await.unwrap();
        let s = settings();
        let scope = Scope::configured(&s).unwrap();
        record(&db, &s, OUTSIDE, 1, ID, 100, 100).await.unwrap();
        record(&db, &s, A, 1, "invalid", 100, 100).await.unwrap();
        record(&db, &s, A, 0, ID, 100, 100).await.unwrap();
        assert!(list(&db, &scope, 100).await.unwrap().is_empty());
        for (chat, user, at) in [(A, 1, 99), (B, 1, 100), (A, 2, 101), (B, 3, 102)] {
            record(&db, &s, chat, user, ID, at, at).await.unwrap();
        }
        assert!(!enabled(&db, &s, A, 101).await.unwrap());
        assert!(enabled(&db, &s, B, 102).await.unwrap());
        let id = active_rule(&db, &s, A, 4, ID, 102).await.unwrap().unwrap();
        db.call(move |conn| {
            let s = settings();
            assert!(rule_active_by_id(conn, &s, A, id, None, 102)?);
            assert!(rule_active_by_id(conn, &s, B, id, Some(4), 102)?);
            assert!(!rule_active_by_id(conn, &s, B, id, Some(3), 102)?);
            assert!(!rule_active_by_id(conn, &s, OUTSIDE, id, None, 102)?);
            assert!(!rule_active_by_id(conn, &s, A, id, None, WINDOW + 100)?);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            list(&db, &scope, 102).await.unwrap(),
            vec![StatusRule {
                id,
                explicit: false,
                count: 3,
                emoji_id: Some(ID.into()),
            }]
        );
        assert_eq!(active_rule(&db, &s, B, 3, ID, 102).await.unwrap(), None);
        assert_eq!(active_rule(&db, &s, OUTSIDE, 4, ID, 102).await.unwrap(), None);
        assert_eq!(active_rule(&db, &s, A, 4, "456", 102).await.unwrap(), None);
        assert!(!enabled(&db, &s, A, WINDOW + 100).await.unwrap());
        assert!(list(&db, &scope, WINDOW + 102).await.unwrap().is_empty());
        db.prune(WINDOW + 102).await.unwrap();
        db.call(|conn| {
            for table in ["status_evidence", "status_rules"] {
                assert_eq!(
                    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0))?,
                    0
                );
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn release_wins_ties_and_late_replays_even_from_another_group() {
        let db = Db::open(":memory:").await.unwrap();
        let s = settings();
        let scope = Scope::configured(&s).unwrap();
        for user in 1..=3 {
            record(&db, &s, A, user, ID, 100, 100).await.unwrap();
        }
        revoke(&db, &s, B, 3, 100).await.unwrap();
        record(&db, &s, B, 3, ID, 100, 100).await.unwrap();
        assert!(!enabled(&db, &s, A, 101).await.unwrap());
        revoke(&db, &s, A, 4, 102).await.unwrap();
        record(&db, &s, B, 4, ID, 101, 101).await.unwrap();
        assert_eq!(list(&db, &scope, 102).await.unwrap()[0].count, 2);
        record(&db, &s, B, 4, ID, 103, 103).await.unwrap();
        revoke(&db, &s, A, 4, 102).await.unwrap();
        assert!(enabled(&db, &s, A, 103).await.unwrap());
        let rule = list(&db, &scope, 103).await.unwrap()[0].id;
        assert!(remove(&db, &scope, 1, rule, 110).await.unwrap());
        for user in 5..=7 {
            record(&db, &s, B, user, ID, 110, 110).await.unwrap();
        }
        assert!(list(&db, &scope, 110).await.unwrap().is_empty());
        record(&db, &s, B, 5, ID, 111, 111).await.unwrap();
        let rows = list(&db, &scope, 111).await.unwrap();
        assert!(rows[0].id > rule);
        assert_eq!(rows[0].count, 1);
        assert_eq!(rows[0].emoji_id.as_deref(), Some(ID));
        assert!(!enabled(&db, &s, B, 111).await.unwrap());
    }

    #[tokio::test]
    async fn explicit_rules_survive_pruning_but_withdrawn_commands_cannot_be_replayed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("status.db");
        let db = Db::open(&path).await.unwrap();
        let s = settings();
        let scope = Scope::configured(&s).unwrap();
        record(&db, &s, A, 42, ID, 100, 100).await.unwrap();
        let id = list(&db, &scope, 100).await.unwrap()[0].id;
        assert!(teach(&db, &scope, 1, "invalid", &[], 100).await.is_err());
        assert_eq!(teach(&db, &scope, 1, ID, &[], 101).await.unwrap(), id);
        assert!(db.seen_teaching_command(scope.admin, 1).await.unwrap());
        assert!(remove(&db, &scope, 1, id, 102).await.is_err());
        db.call(|conn| {
            let (emoji, account): (String, String) = conn.query_row(
                "SELECT r.emoji,e.account FROM status_rules r JOIN status_evidence e ON r.id=e.rule_id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!((emoji.len(), account.len()), (32, 32));
            assert_ne!(emoji, ID);
            assert_ne!(account, "42");
            Ok(())
        })
        .await
        .unwrap();
        let now = WINDOW + 101;
        db.prune(now).await.unwrap();
        assert_eq!(
            list(&db, &scope, now).await.unwrap(),
            vec![StatusRule {
                id,
                explicit: true,
                count: 0,
                emoji_id: Some(ID.into()),
            }]
        );
        assert_eq!(active_rule(&db, &s, B, 42, ID, now).await.unwrap(), Some(id));
        let mut other = scope.clone();
        other.chats.push(OUTSIDE);
        assert!(!remove(&db, &other, 2, id, now).await.unwrap());
        assert!(remove(&db, &scope, 3, id, now).await.unwrap());
        db.close().await.unwrap();
        let db = Db::open(&path).await.unwrap();
        assert!(teach(&db, &scope, 1, ID, &[], now).await.is_err());
        assert!(teach(&db, &scope, 3, ID, &[], now).await.is_err());
        assert!(!enabled(&db, &s, A, now).await.unwrap());
        assert!(teach(&db, &scope, 4, ID, &[], now).await.unwrap() > id);
    }
}
