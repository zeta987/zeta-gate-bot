//! Restore missing direct-join observations from the original gate session.

mod emoji;

use std::collections::BTreeMap;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{Error, Settings, Value, invalid, json};
use crate::db::join_rules::{JOIN_PROFILE_MAX_AGE, join_evidence_ctes};
use crate::learner_features::{DAY, enabled, name};
use crate::spam::normalization::normalize;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Options {
    #[serde(default)]
    apply: bool,
    cutoff: Option<i64>,
    expected: Option<usize>,
    fingerprint: Option<String>,
}

pub(super) fn run(settings: &Settings, now: i64, options: Options) -> Result<Value, Error> {
    let cutoff = options.cutoff.unwrap_or(now);
    if cutoff <= now - 30 * DAY || cutoff > now {
        return Err(invalid("join_names cutoff must be within the last 30 days"));
    }
    if options.apply && (options.cutoff.is_none() || options.expected.is_none() || options.fingerprint.is_none()) {
        return Err(invalid(
            "join_names apply requires the preview cutoff, expected and fingerprint",
        ));
    }
    inventory(settings, now, cutoff, options).map_err(|_| {
        invalid("cannot backfill join names, check database access and schema and repeat the preview if data changed")
    })
}

pub(super) fn emoji_observations(settings: &Settings, now: i64, options: Options) -> Result<Value, Error> {
    let cutoff = options.cutoff.unwrap_or(now);
    if cutoff <= now - 30 * DAY || cutoff > now {
        return Err(invalid("emoji_observations cutoff must be within the last 30 days"));
    }
    if options.apply && (options.cutoff.is_none() || options.expected.is_none() || options.fingerprint.is_none()) {
        return Err(invalid(
            "emoji_observations apply requires the preview cutoff, expected and fingerprint",
        ));
    }
    emoji::inventory(settings, now, cutoff, options).map_err(|_| {
        invalid("cannot backfill join emoji, check database access and schema and repeat the preview if data changed")
    })
}

fn open(settings: &Settings, apply: bool) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        &settings.db_path,
        if apply {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        },
    )?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    if apply {
        conn.pragma_update(None, "foreign_keys", true)?;
    } else {
        conn.pragma_update(None, "query_only", true)?;
    }
    Ok(conn)
}

// Count sessions before checking names or status. A later observation cannot replace
// an empty or invalid first one. A delayed session can also belong to an earlier
// join, so check both histories from one full capture window before its creation
// through its decision. member_joins is shorter lived than the feature rows.
const DIRECT_SESSION: &str = "f.direct_gate_at=f.joined_at
             AND f.requested_at IS NULL AND s.sid=(
                 SELECT min(x.sid) FROM sessions x
                 WHERE x.chat_id=f.chat_id AND x.user_id=f.user_id AND x.kind='direct'
                   AND x.created_at BETWEEN f.joined_at AND f.joined_at+?4
                 HAVING count(*)=1
             )
             AND length(trim(s.sid))>0 AND s.created_at<=?2 AND s.expires_at>s.created_at
             AND s.decided_at BETWEEN s.created_at AND ?2
             AND (s.status IN ('passed','failed','expired')
                  OR (s.status='cancelled' AND s.reason IN ('left','raid')))
             AND s.reason IS NOT 'rejoined'
             AND (f.left_at IS NULL OR f.left_at>=s.created_at)
             AND (f.outcome_at IS NULL OR f.outcome_at>=s.created_at)
             AND NOT EXISTS (
                 SELECT 1 FROM learner_member_features n
                 WHERE n.chat_id=f.chat_id AND n.user_id=f.user_id AND n.episode<>f.episode
                   AND n.joined_at BETWEEN s.created_at-?4 AND s.decided_at
             )
             AND NOT EXISTS (
                 SELECT 1 FROM member_joins j WHERE j.chat_id=f.chat_id AND j.user_id=f.user_id
                   AND j.joined_at<>f.joined_at AND j.joined_at BETWEEN s.created_at-?4 AND s.decided_at
             )
             AND NOT EXISTS (
                 SELECT 1 FROM member_departures d WHERE d.chat_id=f.chat_id AND d.user_id=f.user_id
                   AND d.left_at BETWEEN f.joined_at AND s.created_at
             )";

fn inventory(settings: &Settings, now: i64, cutoff: i64, options: Options) -> rusqlite::Result<Value> {
    let apply = options.apply;
    let mut conn = open(settings, apply)?;
    let tx = if apply {
        conn.transaction_with_behavior(TransactionBehavior::Immediate)?
    } else {
        conn.transaction()?
    };
    // Evidence labels describe the existing CTE only, never an additional positive.
    let sql = format!(
        "{}, evidence AS (
            SELECT chat_id,user_id,episode,max(kind=0) AS positive,max(kind=1) AS rejected,
                   max(kind=2) AS unstarted,max(kind=3) AS raid
            FROM join_evidence GROUP BY chat_id,user_id,episode
         )
         SELECT f.chat_id,f.user_id,f.episode,f.join_name_kind IS NOT NULL,s.user_name,s.status,
                coalesce(e.positive,0),coalesce(e.rejected,0),coalesce(e.unstarted,0),coalesce(e.raid,0),
                coalesce(e.positive AND f.outcome IN ('admin_ban','admin_kick'),0),
                json_array(f.chat_id,f.user_id,f.episode,f.joined_at,f.left_at,f.updated_at,f.expires_at,
                    f.actioned_at,f.outcome,f.outcome_at,f.reversed_at,f.verified,f.join_name_kind,
                    s.sid,s.created_at,s.expires_at,s.decided_at,s.status,s.reason,s.user_name,
                    e.positive,e.rejected,e.unstarted,e.raid)
         FROM learner_member_features f
         LEFT JOIN evidence e USING(chat_id,user_id,episode)
         LEFT JOIN sessions s ON f.join_name_kind IS NULL AND {DIRECT_SESSION}
         WHERE f.chat_id<0 AND f.user_id>0 AND f.is_admin=0
           AND f.joined_at>?1 AND f.joined_at<=?2 AND f.expires_at>?3
         ORDER BY f.chat_id,f.user_id,f.episode",
        join_evidence_ctes()
    );
    let mut batch = Vec::new();
    let mut digest = Sha256::new();
    digest.update(b"join_names-v1");
    digest.update(cutoff.to_be_bytes());
    let mut already = 0usize;
    let mut unmatched = 0usize;
    let mut counts = BTreeMap::new();
    let mut outcomes = BTreeMap::<_, BTreeMap<_, usize>>::new();
    {
        let mut stmt = tx.prepare(&sql)?;
        let mut rows = stmt.query(params![now - 30 * DAY, cutoff, now, JOIN_PROFILE_MAX_AGE])?;
        while let Some(row) = rows.next()? {
            let chat = row.get::<_, i64>(0)?;
            if !enabled(settings, chat) || settings.admin_chat_id == Some(chat) {
                continue;
            }
            if row.get::<_, bool>(3)? {
                already += 1;
                continue;
            }
            let Some(raw) = row
                .get::<_, Option<String>>(4)?
                .filter(|raw| !raw.chars().any(char::is_control) && !normalize(raw).trim().is_empty())
            else {
                unmatched += 1;
                continue;
            };
            let bucket = name::classify(&raw);
            let status = match row.get::<_, String>(5)?.as_str() {
                "passed" => "passed",
                "failed" => "failed",
                "expired" => "expired",
                "cancelled" => "cancelled",
                _ => "other_session",
            };
            *counts.entry(bucket).or_insert(0usize) += 1;
            *outcomes.entry(status).or_default().entry(bucket).or_default() += 1;
            for (index, label) in ["positive", "rejected", "unstarted", "raid", "moderator_removal"]
                .into_iter()
                .enumerate()
            {
                if row.get::<_, bool>(6 + index)? {
                    *outcomes.entry(label).or_default().entry(bucket).or_default() += 1;
                }
            }
            // Bind the whole ordered batch, including source changes within the same
            // bucket. No per-member digest, source name or session leaves this process.
            digest.update(row.get::<_, String>(11)?.as_bytes());
            digest.update(bucket.as_bytes());
            batch.push((chat, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?, bucket));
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
            "UPDATE learner_member_features SET join_name_kind=?4
             WHERE chat_id=?1 AND user_id=?2 AND episode=?3 AND join_name_kind IS NULL",
        )?;
        for (chat, user, episode, bucket) in batch {
            updated += update.execute(params![chat, user, episode, bucket])?;
        }
        if updated != expected || tx.total_changes() != expected as u64 {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    // Evaluate the currently stored observations without advancing the scheduled
    // miner, recording hits or publishing proposals. Release SQLite before mining.
    let inputs = (!apply)
        .then(|| crate::db::join_rules::read_join_rule_inputs(&tx, settings, crate::learner::since(settings, now), now))
        .transpose()?;
    tx.commit()?;
    let replay = inputs.map(|data| {
        let (proposals, diagnostics) = crate::join_rules::mine(
            &data.episodes,
            settings.learner_new_account_id_cutoff,
            &data.existing,
            &data.stored,
            &data.activity,
        );
        json!({"days":settings.learner_lookback_days, "diagnostics":diagnostics,
               "new_proposals":proposals.len()})
    });
    Ok(json!({
        "stored_replay":replay,
        "apply":apply, "cutoff":cutoff, "expected":expected, "fingerprint":fingerprint,
        "already":already, "unmatched":unmatched, "counts":counts, "outcomes":outcomes, "updated":updated
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::maintenance::{Request, request};
    use crate::db::Db;

    const NOW: i64 = 1_800_000_000;

    fn settings(path: &std::path::Path) -> Settings {
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("CAP_ADMIN_KEY", "fake"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("DB_PATH", path.to_str().unwrap()),
            ("MODERATION_MODE", "shadow"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222"),
            ("MODERATION_MODE_OVERRIDES", "-100222:off"),
            ("LEARNER_MODE", "on"),
        ])
        .unwrap()
    }

    async fn fixture(dir: &tempfile::TempDir, n: i64) -> (Settings, Connection) {
        let settings = settings(&dir.path().join("fixture.sqlite"));
        Db::open(&settings.db_path).await.unwrap().close().await.unwrap();
        let db = Connection::open(&settings.db_path).unwrap();
        for user in 1..=n {
            db.execute(
                "INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,expires_at,updated_at)
                 VALUES(-100111,?1,1,?2,?2,0,?3,?2)",
                params![user, NOW - 500, NOW + DAY],
            )
            .unwrap();
            db.execute(
                "INSERT INTO sessions
                 (sid,chat_id,user_id,kind,status,created_at,expires_at,decided_at,user_name)
                 VALUES(?1,-100111,?2,'direct','passed',?3,?3+120,?3+60,'Example Cloud')",
                params![format!("fixture-{user}"), user, NOW - 495],
            )
            .unwrap();
        }
        (settings, db)
    }

    fn apply(report: &Value) -> Options {
        let input = json!({
            "operation":"join_names", "apply":true, "cutoff":report["cutoff"],
            "expected":report["expected"], "fingerprint":report["fingerprint"]
        });
        let Request::JoinNames(options) = request(input.to_string().as_bytes()).unwrap() else {
            panic!()
        };
        options
    }

    #[test]
    fn preview_never_creates_or_migrates_a_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.sqlite");
        let settings = settings(&path);
        let Request::JoinNames(preview) = request(br#"{"operation":"join_names"}"#.as_slice()).unwrap() else {
            panic!()
        };
        assert!(!preview.apply);
        assert!(run(&settings, NOW, preview).is_err());
        assert!(!path.exists());
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE legacy(id INTEGER)")
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(run(&settings, NOW, Options::default()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(request(br#"{"operation":"join_names","chat":-100111}"#.as_slice()).is_err());
    }

    #[tokio::test]
    async fn counts_current_evidence_and_controls_without_creating_labels_or_exposing_names() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, db) = fixture(&dir, 5).await;
        db.execute_batch(
            "UPDATE sessions SET user_name='ABCDEF',status='failed',reason='cap_failed:invalid' WHERE user_id=2;
             INSERT INTO verification_rejections(sid,attempt_key,at)
                SELECT sid,'first',created_at+1 FROM sessions WHERE user_id=2
                UNION ALL SELECT sid,'second',created_at+2 FROM sessions WHERE user_id=2;
             UPDATE sessions SET status='expired',reason='timeout',user_name='黑充渠道',
                decided_at=expires_at,unstarted_timeout_at=expires_at WHERE user_id=3;
             UPDATE sessions SET status='failed',reason='admin:7',user_name='Example' WHERE user_id=4;
             UPDATE learner_member_features SET outcome='admin_kick',outcome_at=joined_at+65,
                 actioned_at=joined_at+65 WHERE user_id=4;
             INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at
                FROM learner_member_features WHERE user_id=4;
             UPDATE learner_member_features SET join_name_kind='caps' WHERE user_id=5;",
        )
        .unwrap();
        let report = run(&settings, NOW, Options::default()).unwrap();
        assert_eq!(report["expected"], 4);
        assert!(report["stored_replay"]["diagnostics"]["candidates"].as_u64().unwrap() > 0);
        assert_eq!(report["stored_replay"]["new_proposals"], 0);
        assert_eq!(report["already"], 1);
        assert_eq!(report["unmatched"], 0);
        assert_eq!(report["updated"], 0);
        assert_eq!(report["counts"], json!({"caps":1,"words":1,"promo":1,"other":1}));
        for (label, bucket) in [
            ("passed", "words"),
            ("rejected", "caps"),
            ("unstarted", "promo"),
            ("positive", "other"),
            ("moderator_removal", "other"),
        ] {
            assert_eq!(report["outcomes"][label], json!({(bucket):1}));
        }
        for private in ["Example", "ABCDEF", "黑充", "-100111", "fixture-", "admin:7"] {
            assert!(!report.to_string().contains(private));
        }
        let repeat = Options {
            cutoff: Some(NOW),
            ..Default::default()
        };
        assert_eq!(run(&settings, NOW + 1, repeat).unwrap(), report);
        assert_eq!(run(&settings, NOW + 1, apply(&report)).unwrap()["updated"], 4);
        assert!(run(&settings, NOW + 1, apply(&report)).is_err());
        let after = run(&settings, NOW + 1, Options::default()).unwrap();
        assert_eq!(after["already"], 5);
        assert_eq!(after["expected"], 0);
        assert_eq!(run(&settings, NOW + 1, apply(&after)).unwrap()["updated"], 0);
        let unchanged = db
            .query_row(
                "SELECT count(*) FROM learner_member_features WHERE updated_at=?1 AND expires_at=?2
             AND name_kind IS NULL AND outcome=CASE WHEN user_id=4 THEN 'admin_kick' ELSE 'none' END
             AND join_name_kind=CASE user_id WHEN 1 THEN 'words' WHEN 3 THEN 'promo'
                 WHEN 4 THEN 'other' ELSE 'caps' END",
                [NOW - 500, NOW + DAY],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(unchanged, 5);
    }

    #[tokio::test]
    async fn rejects_ambiguous_missing_late_or_unrelated_observations() {
        let dir = tempfile::tempdir().unwrap();
        let (mut settings, db) = fixture(&dir, 19).await;
        db.execute_batch(
            "UPDATE sessions SET user_name='' WHERE user_id IN (1,2);
             INSERT INTO sessions(sid,chat_id,user_id,kind,status,created_at,expires_at,user_name)
             SELECT 'duplicate',chat_id,user_id,kind,status,created_at+1,expires_at,'ABCDEF' FROM sessions WHERE user_id=2;
             UPDATE sessions SET kind='request' WHERE user_id=3;
             UPDATE sessions SET chat_id=-100222 WHERE user_id=4;
             UPDATE sessions SET user_id=40 WHERE user_id=5;
             UPDATE sessions SET created_at=created_at-6 WHERE user_id=6;
             UPDATE sessions SET created_at=created_at+176,expires_at=expires_at+176,decided_at=decided_at+176 WHERE user_id=7;
             UPDATE learner_member_features SET is_admin=1 WHERE user_id=8;
             UPDATE learner_member_features SET direct_gate_at=NULL WHERE user_id=9;
             UPDATE learner_member_features SET requested_at=joined_at-60 WHERE user_id=10;
             UPDATE learner_member_features SET expires_at=joined_at+500 WHERE user_id=11;
             UPDATE learner_member_features SET left_at=joined_at+2 WHERE user_id=12;
             INSERT INTO member_joins SELECT chat_id,user_id,joined_at+1 FROM learner_member_features WHERE user_id=13;
             INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,is_admin,expires_at,updated_at)
                 SELECT chat_id,user_id,2,joined_at+6,0,expires_at,updated_at FROM learner_member_features WHERE user_id=14;
             INSERT INTO member_departures SELECT chat_id,user_id,joined_at+2,1 FROM learner_member_features WHERE user_id=15;
             UPDATE sessions SET user_name=char(8203)||' ' WHERE user_id=16;
             UPDATE learner_member_features SET chat_id=-100222 WHERE user_id=17;
             UPDATE sessions SET chat_id=-100222 WHERE user_id=17;
             UPDATE learner_member_features SET chat_id=-100333 WHERE user_id=18;
             UPDATE sessions SET chat_id=-100333 WHERE user_id=18;
             UPDATE learner_member_features SET joined_at=joined_at-2592000,direct_gate_at=joined_at-2592000 WHERE user_id=19;
             UPDATE sessions SET created_at=created_at-2592000,expires_at=expires_at-2592000,
                 decided_at=decided_at-2592000 WHERE user_id=19;",
        ).unwrap();
        let report = run(&settings, NOW, Options::default()).unwrap();
        assert_eq!(report["expected"], 0);
        assert_eq!(report["unmatched"], 15);
        assert_eq!(run(&settings, NOW, apply(&report)).unwrap()["updated"], 0);
        db.execute_batch("UPDATE sessions SET user_name='Example' WHERE user_id=1")
            .unwrap();
        settings.learner_on = false;
        assert_eq!(run(&settings, NOW, Options::default()).unwrap()["expected"], 0);
    }

    #[tokio::test]
    async fn delayed_session_cannot_supply_a_second_join_even_when_its_status_looks_valid() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, db) = fixture(&dir, 3).await;
        db.execute_batch(
            "UPDATE sessions SET created_at=created_at+7 WHERE user_id=1;
             INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,direct_gate_at,direct_gate_raid,is_admin,expires_at,updated_at)
                 SELECT chat_id,user_id,2,joined_at+10,joined_at+10,1,0,expires_at,updated_at+10
                 FROM learner_member_features WHERE user_id=1;
             INSERT INTO member_joins SELECT chat_id,user_id,joined_at-10 FROM learner_member_features WHERE user_id=2;
             UPDATE sessions SET status='cancelled',reason='rejoined' WHERE user_id=3;",
        )
        .unwrap();
        for revision in [
            "UPDATE sessions SET status='cancelled',reason='rejoined' WHERE user_id=1",
            "UPDATE sessions SET status='passed',reason=NULL WHERE user_id=1",
        ] {
            db.execute_batch(revision).unwrap();
            let report = run(&settings, NOW, Options::default()).unwrap();
            assert_eq!(report["expected"], 0);
            assert_eq!(report["unmatched"], 4);
            assert_eq!(run(&settings, NOW, apply(&report)).unwrap()["updated"], 0);
        }
    }

    #[tokio::test]
    async fn only_completed_unambiguous_sessions_can_supply_the_join_name() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, db) = fixture(&dir, 8).await;
        db.execute_batch(
            "UPDATE sessions SET status='pending' WHERE user_id=1;
             UPDATE sessions SET status='review' WHERE user_id=2;
             UPDATE sessions SET status='profile_ban_pending' WHERE user_id=3;
             UPDATE sessions SET decided_at=NULL WHERE user_id=4;
             UPDATE sessions SET decided_at=created_at-1 WHERE user_id=5;
             UPDATE sessions SET decided_at=created_at+500 WHERE user_id=6;
             INSERT INTO sessions(sid,chat_id,user_id,kind,status,created_at,expires_at,user_name)
                 SELECT 'earlier',chat_id,user_id,kind,'pending',created_at-1,expires_at,'ABCDEF'
                 FROM sessions WHERE user_id=7;
             UPDATE sessions SET status='cancelled',reason='raid' WHERE user_id=8;",
        )
        .unwrap();
        let report = run(&settings, NOW, Options::default()).unwrap();
        assert_eq!(report["expected"], 1);
        assert_eq!(report["unmatched"], 7);
        assert_eq!(report["outcomes"]["cancelled"]["words"], 1);
    }

    #[tokio::test]
    async fn trigger_side_effects_roll_back_buckets_rules_and_reviews() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, db) = fixture(&dir, 2).await;
        db.execute_batch(
            "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
             VALUES(1,'bio_destination+premium',9000000000,
                 'moderator_removal','shadow',1,1,1,'{}');
             INSERT INTO join_rule_holdout_reviews VALUES(1,'fixture-1',-100111,1,2,1);
             CREATE TRIGGER change_rule AFTER UPDATE OF join_name_kind ON learner_member_features
                 WHEN NEW.user_id=2 BEGIN UPDATE join_rules SET state='disabled' WHERE id=1; END;",
        )
        .unwrap();
        let report = run(&settings, NOW, Options::default()).unwrap();
        assert_eq!(report["expected"], 2);
        assert!(run(&settings, NOW, apply(&report)).is_err());
        let untouched = db
            .query_row(
                "SELECT (SELECT count(*) FROM learner_member_features WHERE join_name_kind IS NULL)=2
                AND (SELECT state FROM join_rules WHERE id=1)='shadow'
                AND EXISTS(SELECT 1 FROM join_rule_holdout_reviews WHERE rule_id=1 AND session_id='fixture-1')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .unwrap();
        assert!(untouched);
    }

    #[tokio::test]
    async fn stale_confirmation_or_partial_writes_leave_every_bucket_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, db) = fixture(&dir, 2).await;
        let before = run(&settings, NOW, Options::default()).unwrap();
        for invalid in [
            Options {
                cutoff: None,
                ..apply(&before)
            },
            Options {
                cutoff: Some(NOW + 1),
                ..apply(&before)
            },
            Options {
                cutoff: Some(NOW - 1),
                ..apply(&before)
            },
            Options {
                expected: None,
                ..apply(&before)
            },
            Options {
                expected: Some(1),
                ..apply(&before)
            },
            Options {
                fingerprint: None,
                ..apply(&before)
            },
        ] {
            assert!(run(&settings, NOW, invalid).is_err());
        }
        db.execute_batch("UPDATE sessions SET user_name='Blue Sky' WHERE user_id=1")
            .unwrap();
        let after = run(&settings, NOW, Options::default()).unwrap();
        assert_eq!(before["counts"], after["counts"]);
        assert!(run(&settings, NOW, apply(&before)).is_err());
        db.execute_batch(
            "CREATE TRIGGER skip_second BEFORE UPDATE OF join_name_kind ON learner_member_features
             WHEN NEW.user_id=2 BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
        assert!(run(&settings, NOW, apply(&after)).is_err());
        let written = db
            .query_row(
                "SELECT count(*) FROM learner_member_features WHERE join_name_kind IS NOT NULL",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(written, 0);
    }
}
