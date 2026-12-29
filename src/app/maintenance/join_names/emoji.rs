//! Backfill observations only. Never derive a decision or an absent status from a missing card.

use super::{DAY, DIRECT_SESSION, JOIN_PROFILE_MAX_AGE, Options, Settings, Value, enabled, json, normalize, open};
use crate::db::status::rule_active_by_id;
use crate::learner_features::emoji::{name_digest, name_sequence};
use rusqlite::{TransactionBehavior, params};
use sha2::{Digest, Sha256};

// A Telegram service identity cannot be a member or the human who closed a review.
fn human(id: i64) -> bool {
    id > 0 && !matches!(id, 1_087_968_824 | 136_817_688 | 777_000)
}

fn positive(text: &str) -> Option<i64> {
    text.parse::<i64>().ok().filter(|id| *id > 0 && id.to_string() == text)
}

// Only the exact status and status-bearing sample cards carry a status rule.
// A reason on its own, including an administrator decision, establishes nothing.
fn bound_rule(flags: &str, reason: &str, admin: Option<i64>, joined: i64, user: i64) -> Option<i64> {
    let actor = positive(reason.strip_prefix("admin:")?)?;
    let [kind, destination, message, at] = serde_json::from_str::<[String; 4]>(flags).ok()?;
    if !human(actor) || actor == user || destination != admin?.to_string() || positive(&at)? != joined {
        return None;
    }
    positive(&message)?;
    match kind.split(':').collect::<Vec<_>>().as_slice() {
        ["status", rule] => positive(rule),
        ["sample", sample, rule] if positive(sample).is_some() => positive(rule),
        _ => None,
    }
}

pub(super) fn inventory(settings: &Settings, now: i64, cutoff: i64, options: Options) -> rusqlite::Result<Value> {
    let apply = options.apply;
    let mut conn = open(settings, apply)?;
    let tx = if apply {
        conn.transaction_with_behavior(TransactionBehavior::Immediate)?
    } else {
        conn.transaction()?
    };
    let sql = format!(
        "SELECT f.chat_id,f.user_id,f.episode,f.joined_at,f.join_name_emoji_hmac IS NULL,
                f.join_status_rule IS NULL,s.user_name,k.secret,
                CASE WHEN s.status IN ('passed','failed') AND s.decided_at<=s.expires_at THEN s.flags END,
                s.reason,
                json_array(f.chat_id,f.user_id,f.episode,f.joined_at,f.left_at,f.updated_at,f.expires_at,
                    f.actioned_at,f.outcome,f.outcome_at,f.reversed_at,f.verified,f.join_name_emoji_hmac,f.join_status_rule,
                    s.sid,s.created_at,s.expires_at,s.decided_at,s.status,s.reason,s.flags,s.user_name)
         FROM learner_member_features f
         LEFT JOIN learner_feature_chat_keys k ON k.chat_id=f.chat_id
         LEFT JOIN sessions s ON (f.join_name_emoji_hmac IS NULL OR f.join_status_rule IS NULL) AND {DIRECT_SESSION}
         WHERE f.chat_id<0 AND f.user_id>0 AND f.is_admin=0
           AND f.joined_at>?1 AND f.joined_at<=?2 AND f.expires_at>?3
         ORDER BY f.chat_id,f.user_id,f.episode"
    );
    let mut batch = Vec::new();
    let mut digest = Sha256::new();
    digest.update(b"emoji_observations-v1");
    digest.update(cutoff.to_be_bytes());
    let (mut already, mut unmatched, mut with_emoji, mut without_emoji, mut statuses) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    {
        let mut stmt = tx.prepare(&sql)?;
        let mut rows = stmt.query(params![now - 30 * DAY, cutoff, now, JOIN_PROFILE_MAX_AGE])?;
        while let Some(row) = rows.next()? {
            let (chat, user, episode, joined) = (row.get(0)?, row.get(1)?, row.get::<_, i64>(2)?, row.get(3)?);
            if !human(user)
                || !enabled(settings, chat)
                || settings.admin_chat_id == Some(chat)
                || settings.is_profile_attribution_test_chat(chat)
            {
                continue;
            }
            let (need_name, need_status) = (row.get::<_, bool>(4)?, row.get::<_, bool>(5)?);
            if !need_name && !need_status {
                already += 1;
                continue;
            }
            let Some(raw) = row
                .get::<_, Option<String>>(6)?
                .filter(|raw| !raw.chars().any(char::is_control) && !normalize(raw).trim().is_empty())
            else {
                unmatched += 1;
                continue;
            };
            let name = if need_name {
                match name_sequence(&raw, None) {
                    Some(seq) => row
                        .get::<_, Option<Vec<u8>>>(7)?
                        .filter(|key| key.len() == 32)
                        .map(|key| name_digest(&key, &seq)),
                    None => Some(String::new()),
                }
            } else {
                None
            };
            let status = if need_status
                && let Some(flags) = row.get::<_, Option<String>>(8)?
                && let Some(reason) = row.get::<_, Option<String>>(9)?
                && let Some(rule) = bound_rule(&flags, &reason, settings.admin_chat_id, joined, user)
                && rule_active_by_id(&tx, settings, chat, rule, Some(user), now)?
            {
                Some(rule)
            } else {
                None
            };
            if name.is_none() && status.is_none() {
                unmatched += 1;
                continue;
            }
            if let Some(name) = &name {
                if name.is_empty() {
                    without_emoji += 1;
                } else {
                    with_emoji += 1;
                }
            }
            statuses += usize::from(status.is_some());
            digest.update(row.get::<_, String>(10)?.as_bytes());
            digest.update(json!([name, status]).to_string().as_bytes());
            batch.push((chat, user, episode, name, status));
        }
    }
    let fingerprint = hex::encode(digest.finalize());
    let expected = batch.len();
    let mut updated = 0usize;
    if apply {
        if options.expected != Some(expected) || options.fingerprint.as_deref() != Some(fingerprint.as_str()) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut update = tx.prepare(
            "UPDATE learner_member_features SET
                join_name_emoji_hmac=coalesce(join_name_emoji_hmac,?4),
                join_status_rule=coalesce(join_status_rule,?5)
             WHERE chat_id=?1 AND user_id=?2 AND episode=?3
               AND (?4 IS NULL OR join_name_emoji_hmac IS NULL)
               AND (?5 IS NULL OR join_status_rule IS NULL)",
        )?;
        for (chat, user, episode, name, status) in batch {
            updated += update.execute(params![chat, user, episode, name, status])?;
        }
        if updated != expected || tx.total_changes() != expected as u64 {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    tx.commit()?;
    Ok(json!({
        "apply":apply, "cutoff":cutoff, "expected":expected, "fingerprint":fingerprint,
        "already":already, "unmatched":unmatched, "updated":updated,
        "with_emoji":with_emoji, "without_emoji":without_emoji, "exact_status":statuses
    }))
}

#[cfg(test)]
mod tests {
    use super::super::emoji_observations;
    use super::*;
    use crate::db::Db;
    use crate::learner_features::hashed;
    use crate::teaching::Scope;
    use rusqlite::Connection;

    const NOW: i64 = 1_800_000_000;
    const JOINED: i64 = NOW - 500;

    async fn fixture(dir: &tempfile::TempDir, n: i64) -> (Settings, Connection) {
        let settings = Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("CAP_ADMIN_KEY", "fake"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("DB_PATH", dir.path().join("fixture.sqlite").to_str().unwrap()),
            ("MODERATION_MODE", "enforce"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222,-100333"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
            ("LEARNER_MODE", "on"),
            ("JOIN_RULES", "auto"),
        ])
        .unwrap();
        let db = Db::open(&settings.db_path).await.unwrap();
        let scope = Scope::configured(&settings).unwrap();
        assert_eq!(
            crate::status::teach(&db, &scope, 1, "1234567890123456789", &[], JOINED - 1)
                .await
                .unwrap(),
            1
        );
        db.close().await.unwrap();
        let conn = Connection::open(&settings.db_path).unwrap();
        for (chat, key) in [(-100111, 1u8), (-100222, 2u8)] {
            conn.execute(
                "INSERT INTO learner_feature_chat_keys(chat_id,secret,created_at) VALUES(?,?,?)",
                params![chat, vec![key; 32], JOINED],
            )
            .unwrap();
        }
        for user in 1..=n {
            conn.execute(
                "INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,expires_at,updated_at)
                 VALUES(-100111,?1,1,?2,?2,0,?3,?2)",
                params![user, JOINED, NOW + DAY],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sessions
                 (sid,chat_id,user_id,kind,status,created_at,expires_at,decided_at,user_name,reason,flags)
                 VALUES(?1,-100111,?2,'direct','passed',?3,?3+120,?3+60,'alice 🚀🍇🚀','admin:99',?4)",
                params![
                    format!("fixture-{user}"),
                    user,
                    JOINED,
                    json!(["status:1", "-100999", user.to_string(), JOINED.to_string()]).to_string()
                ],
            )
            .unwrap();
        }
        (settings, conn)
    }

    fn apply(preview: &Value) -> Options {
        Options {
            apply: true,
            cutoff: preview["cutoff"].as_i64(),
            expected: preview["expected"].as_u64().map(|n| n as usize),
            fingerprint: preview["fingerprint"].as_str().map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn emoji_preview_and_apply_only_fill_known_missing_observations() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, conn) = fixture(&dir, 6).await;
        conn.execute_batch(
            "UPDATE sessions SET user_name='alice',flags=NULL,reason='cap_ok' WHERE user_id=2;
             UPDATE sessions SET chat_id=-100222,flags=replace(flags,'status:1','sample:8:1') WHERE user_id=3;
             UPDATE learner_member_features SET chat_id=-100222 WHERE user_id=3;
             UPDATE learner_member_features SET join_status_rule=0 WHERE user_id=4;
             UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE user_id=5;
             UPDATE learner_member_features SET join_status_rule=0,join_name_emoji_hmac='' WHERE user_id=6;",
        )
        .unwrap();
        let preview = emoji_observations(&settings, NOW, Options::default()).unwrap();
        assert_eq!(preview["expected"], 5);
        assert_eq!(preview["updated"], 0);
        assert_eq!(preview["already"], 1);
        assert_eq!(preview["with_emoji"], 3);
        assert_eq!(preview["without_emoji"], 1);
        assert_eq!(preview["exact_status"], 3);
        for private in ["alice", "🚀", "-100111", "fixture-", "admin:99", "status:1"] {
            assert!(!preview.to_string().contains(private));
        }
        assert_eq!(
            emoji_observations(&settings, NOW + 1, apply(&preview)).unwrap()["updated"],
            5
        );
        let rows = conn
            .prepare(
                "SELECT join_name_emoji_hmac,join_status_rule FROM learner_member_features
             WHERE updated_at=joined_at AND outcome='none' AND join_name_kind IS NULL ORDER BY user_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let digest = |key| hashed(&[key; 32], b"join-name-emoji-v1", "🚀🍇🚀");
        assert_eq!(
            rows,
            vec![
                (digest(1), Some(1)),
                (String::new(), None),
                (digest(2), Some(1)),
                (digest(1), Some(0)),
                (String::new(), Some(1)),
                (String::new(), Some(0))
            ]
        );
        assert!(emoji_observations(&settings, NOW, apply(&preview)).is_err());
        assert_eq!(
            emoji_observations(&settings, NOW, Options::default()).unwrap()["expected"],
            0
        );
    }

    #[tokio::test]
    async fn ambiguous_joins_missing_keys_and_unbound_or_retired_statuses_stay_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, conn) = fixture(&dir, 12).await;
        conn.execute_batch(
            "INSERT INTO sessions(sid,chat_id,user_id,kind,status,created_at,expires_at)
                SELECT 'duplicate',chat_id,user_id,kind,'pending',created_at+1,expires_at FROM sessions WHERE user_id=1;
             INSERT INTO member_joins SELECT chat_id,user_id,joined_at+1 FROM learner_member_features WHERE user_id=2;
             UPDATE sessions SET kind='request' WHERE user_id=3;
             UPDATE sessions SET chat_id=-100333 WHERE user_id=4;
             UPDATE learner_member_features SET chat_id=-100333 WHERE user_id=4;
             UPDATE sessions SET flags=NULL WHERE user_id=5;
             UPDATE sessions SET flags=replace(flags,'status:1','sample:8') WHERE user_id=6;
             UPDATE sessions SET flags=replace(flags,'-100999','-100111') WHERE user_id=7;
             UPDATE sessions SET flags='invalid' WHERE user_id=8;
             UPDATE sessions SET reason='admin:1087968824' WHERE user_id=9;
             UPDATE sessions SET decided_at=expires_at+1 WHERE user_id=10;
             UPDATE sessions SET user_id=1087968824 WHERE user_id=11;
             UPDATE learner_member_features SET user_id=1087968824 WHERE user_id=11;
             UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE user_id>=5;",
        )
        .unwrap();
        let preview = emoji_observations(&settings, NOW, Options::default()).unwrap();
        assert_eq!(preview["expected"], 1);
        assert_eq!(preview["exact_status"], 1);
        conn.execute_batch(
            "UPDATE status_rules SET explicit=0;
             INSERT INTO status_evidence(scope,account,rule_id,at)
             SELECT scope,'old',id,1 FROM status_rules;",
        )
        .unwrap();
        assert_eq!(
            emoji_observations(&settings, NOW, Options::default()).unwrap()["expected"],
            0
        );
        conn.execute_batch(
            "DELETE FROM status_evidence;
             UPDATE status_rules SET id=2,explicit=1;",
        )
        .unwrap();
        assert!(emoji_observations(&settings, NOW, apply(&preview)).is_err());
        assert_eq!(
            emoji_observations(&settings, NOW, Options::default()).unwrap()["expected"],
            0
        );
    }

    #[tokio::test]
    async fn emoji_apply_rejects_changed_sources_and_rolls_back_partial_updates() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, conn) = fixture(&dir, 2).await;
        let before = emoji_observations(&settings, NOW, Options::default()).unwrap();
        conn.execute_batch("UPDATE sessions SET user_name='Example 🚀🍇🚀' WHERE user_id=1")
            .unwrap();
        assert!(emoji_observations(&settings, NOW, apply(&before)).is_err());
        let after = emoji_observations(&settings, NOW, Options::default()).unwrap();
        assert_eq!(before["expected"], after["expected"]);
        conn.execute_batch(
            "CREATE TRIGGER skip_second BEFORE UPDATE OF join_status_rule ON learner_member_features
             WHEN NEW.user_id=2 BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
        assert!(emoji_observations(&settings, NOW, apply(&after)).is_err());
        assert_eq!(conn.query_row(
            "SELECT count(*) FROM learner_member_features WHERE join_name_emoji_hmac IS NOT NULL OR join_status_rule IS NOT NULL",
            [], |r| r.get::<_, i64>(0)
        ).unwrap(), 0);
    }
}
