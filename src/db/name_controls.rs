//! Independent follow-up observations for manual name-pattern review only.

use std::{collections::BTreeSet, sync::Arc};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::learner_features::{RETENTION, chat_key, ensure_chat_key};
use super::name_pattern::{eligible_members_sql, needs_name_controls};
use super::{Db, DbError};
use crate::config::Settings;
use crate::learner_features::{DAY, Identity, LookupKind, Request, enabled, hashed};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS learner_name_controls (
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, episode INTEGER NOT NULL, observed_at INTEGER NOT NULL,
    name_kind TEXT NOT NULL CHECK(name_kind IN ('words','caps','promo','other')),
    has_username INTEGER NOT NULL CHECK(has_username IN (0,1)),
    photo_bucket TEXT NOT NULL CHECK(photo_bucket IN ('0','1','2+')),
    bio_flags INTEGER NOT NULL CHECK(bio_flags IN (0,1,3,5,7)),
    PRIMARY KEY(chat_id,user_id),
    FOREIGN KEY(chat_id,user_id,episode) REFERENCES learner_member_features(chat_id,user_id,episode) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS learner_name_controls_age ON learner_name_controls(observed_at);
";

pub(super) fn remaining(conn: &Connection, now: i64, limit: usize) -> rusqlite::Result<usize> {
    let start = now.div_euclid(DAY) * DAY;
    conn.prepare_cached(
        "SELECT count(*) FROM learner_profile_lookups WHERE attempted_at>=?1 AND attempted_at<?2
           AND kind IN ('sample','name_control','control')",
    )?
    .query_row(params![start, start + DAY], |row| {
        Ok(limit.saturating_sub(row.get::<_, i64>(0)? as usize))
    })
}

pub(super) fn control_key(key: &[u8], user: i64) -> String {
    hashed(key, b"name-control-member", &user.to_string())
}

// A first-post lookup alone can be followed up after a full day. Other ordinary attempts
// keep their 30-day cooldown, even if the episode that initiated one has already expired.
// Return Some(true) for the first-post group so they get priority over unsampled accounts.
pub(super) fn available(
    conn: &Connection,
    key: &[u8],
    chat: i64,
    user: i64,
    now: i64,
    claimed: Option<i64>,
) -> rusqlite::Result<Option<bool>> {
    conn.prepare_cached(
        "WITH ordinary AS (
             SELECT attempted_at,kind FROM learner_profile_lookups WHERE member_hmac=?1 AND attempted_at>?2
         )
         SELECT EXISTS(SELECT 1 FROM ordinary)
         WHERE NOT EXISTS (SELECT 1 FROM ordinary WHERE kind<>'first_post' OR attempted_at>?3)
           AND NOT EXISTS (
               SELECT 1 FROM learner_member_features p WHERE p.chat_id=?4 AND p.user_id=?5
                 AND (p.profile_sampled_at>?2 OR (p.profile_fetch_kind IS NOT 'join' AND (
                     (p.profile_fetched_at>?2 AND (p.profile_fetch_kind IS NOT 'first_post' OR p.profile_fetched_at>?3))
                     OR (p.profile_claimed_at>?2 AND NOT EXISTS (
                         SELECT 1 FROM ordinary WHERE attempted_at=p.profile_claimed_at
                     ))
                 )))
           )
           AND NOT EXISTS (SELECT 1 FROM learner_name_controls WHERE chat_id=?4 AND user_id=?5 AND observed_at>?2)
           AND (SELECT max(attempted_at) FROM learner_profile_lookups
                WHERE member_hmac=?6 AND kind IN ('name_control','control') AND attempted_at>?2) IS ?7",
    )?
    .query_row(
        params![
            hashed(key, b"profile-member", &user.to_string()),
            now - RETENTION,
            now - DAY,
            chat,
            user,
            control_key(key, user),
            claimed
        ],
        |row| row.get(0),
    )
    .optional()
}

fn still_eligible(conn: &Connection, request: Request, now: i64) -> rusqlite::Result<bool> {
    let eligible: bool = conn
        .prepare_cached(&format!(
            "WITH eligible AS ({}) SELECT EXISTS(SELECT 1 FROM eligible WHERE user_id=?4 AND episode=?5)",
            eligible_members_sql()
        ))?
        .query_row(
            params![now - RETENTION, now, request.chat, request.user, request.episode],
            |row| row.get(0),
        )?;
    Ok(eligible && needs_name_controls(conn, request.chat, now)?)
}

impl Db {
    pub(crate) async fn name_control_candidates(
        &self,
        settings: Arc<Settings>,
        now: i64,
        limit: usize,
    ) -> Result<Vec<Request>, DbError> {
        self.call(move |conn| {
            let limit = limit.min(remaining(conn, now, settings.learner_trusted_sample_per_day)?);
            if limit == 0 {
                return Ok(Vec::new());
            }
            let day = now.div_euclid(DAY);
            let mut selected = BTreeSet::new();
            let mut chats = conn.prepare_cached(
                "SELECT DISTINCT chat_id FROM learner_member_features INDEXED BY learner_features_outcome
                 WHERE outcome_at BETWEEN ?1 AND ?2 AND outcome='admin_kick'",
            )?;
            let mut members = conn.prepare_cached(&format!(
                "WITH eligible AS ({}) SELECT user_id,episode,trusted FROM eligible",
                eligible_members_sql()
            ))?;
            for chat in chats.query_map(params![now - RETENTION, now], |r| r.get::<_, i64>(0))? {
                let chat = chat?;
                if !enabled(&settings, chat)
                    || settings.join_rule_enforcement_destination(chat).is_none()
                    || !needs_name_controls(conn, chat, now)?
                {
                    continue;
                }
                let key = ensure_chat_key(conn, chat, now)?;
                let mut rows = members.query(params![now - RETENTION, now, chat])?;
                while let Some(row) = rows.next()? {
                    let (user, episode, trusted) = (row.get(0)?, row.get(1)?, row.get::<_, bool>(2)?);
                    let Some(first_post) = available(conn, &key, chat, user, now, None)? else {
                        continue;
                    };
                    let rank = hashed(&key, b"name-control-sample", &format!("{day}:{user}"));
                    selected.insert((!first_post, !trusted, rank, chat, user, episode));
                    if selected.len() > limit {
                        selected.pop_last();
                    }
                }
            }
            Ok(selected
                .into_iter()
                .map(|(_, _, _, chat, user, episode)| Request {
                    chat,
                    user,
                    episode,
                    kind: LookupKind::NameControl(day),
                })
                .collect())
        })
        .await
    }

    pub(crate) async fn claim_name_control(
        &self,
        request: Request,
        now: i64,
        daily_limit: usize,
    ) -> Result<bool, DbError> {
        if request.kind != LookupKind::NameControl(now.div_euclid(DAY)) {
            return Ok(false);
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if remaining(&tx, now, daily_limit)? == 0 || !still_eligible(&tx, request, now)? {
                return Ok(false);
            }
            let key = ensure_chat_key(&tx, request.chat, now)?;
            if available(&tx, &key, request.chat, request.user, now, None)?.is_none() {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO learner_profile_lookups VALUES(?1,?2,'name_control')",
                params![control_key(&key, request.user), now],
            )?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    pub(crate) async fn release_name_control(&self, request: Request, claimed: i64) -> Result<(), DbError> {
        if request.kind != LookupKind::NameControl(claimed.div_euclid(DAY)) {
            return Ok(());
        }
        self.call(move |conn| {
            if let Some(key) = chat_key(conn, request.chat)? {
                conn.execute(
                    "DELETE FROM learner_profile_lookups WHERE member_hmac=?1 AND attempted_at=?2 AND kind='name_control'
                     AND NOT EXISTS (SELECT 1 FROM learner_name_controls
                         WHERE chat_id=?3 AND user_id=?4 AND observed_at>=?2)",
                    params![control_key(&key, request.user), claimed, request.chat, request.user],
                )?;
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn save_name_control(
        &self,
        request: Request,
        claimed: i64,
        now: i64,
        identity: Identity,
        photo: &'static str,
        bio: u8,
    ) -> Result<bool, DbError> {
        if request.kind != LookupKind::NameControl(claimed.div_euclid(DAY))
            || now < claimed
            || now.div_euclid(DAY) != claimed.div_euclid(DAY)
        {
            return Ok(false);
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(key) = chat_key(&tx, request.chat)? else {
                return Ok(false);
            };
            if available(&tx, &key, request.chat, request.user, now, Some(claimed))?.is_none()
                || !still_eligible(&tx, request, now)?
            {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO learner_name_controls
                 (chat_id,user_id,episode,observed_at,name_kind,has_username,photo_bucket,bio_flags)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(chat_id,user_id) DO UPDATE SET episode=excluded.episode,observed_at=excluded.observed_at,
                     name_kind=excluded.name_kind,has_username=excluded.has_username,
                     photo_bucket=excluded.photo_bucket,bio_flags=excluded.bio_flags",
                params![
                    request.chat,
                    request.user,
                    request.episode,
                    now,
                    identity.name_kind,
                    identity.username,
                    photo,
                    bio
                ],
            )?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: i64 = -100111;
    const NOW: i64 = 40 * DAY + 600;

    fn settings() -> Arc<Settings> {
        Arc::new(
            Settings::from_pairs([
                ("BOT_TOKEN", "123456:replace-me"),
                ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
                ("PUBLIC_BASE_URL", "https://example.com"),
                ("MODERATION_MODE", "confirmed"),
                ("ADMIN_CHAT_ID", "-1001234567891"),
                ("LEARNER_MODE", "on"),
                ("LEARNER_TRUSTED_SAMPLE_PER_DAY", "2"),
            ])
            .unwrap(),
        )
    }

    fn request(user: i64) -> Request {
        Request {
            chat: CHAT,
            user,
            episode: 1,
            kind: LookupKind::NameControl(NOW.div_euclid(DAY)),
        }
    }

    fn identity() -> Identity {
        Identity {
            name_emoji: None,
            script: "latin_only",
            name_kind: "other",
            styled: false,
            username: true,
            premium: false,
        }
    }

    async fn save(db: &Db, request: Request, claimed: i64) -> bool {
        db.save_name_control(request, claimed, NOW + 2, identity(), "2+", 3)
            .await
            .unwrap()
    }

    // Five qualifying manual removals across two days, then two active, trusted members
    // with no known join date or role. The daily ordinary selection already ran.
    async fn fixture() -> Db {
        let db = Db::open(":memory:").await.unwrap();
        db.call(|conn| {
            conn.execute(
                "WITH ids(id) AS (VALUES(1),(2),(3),(4),(5)),
                    joins(id,at) AS (SELECT id,?2-?3*(3+(id=5)) FROM ids)
                 INSERT INTO learner_member_features(
                     chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,join_profile_fetched_at,
                     join_name_kind,join_has_username,join_photo_bucket,join_bio_flags,
                     outcome,outcome_at,actioned_at,expires_at,updated_at)
                 SELECT ?1,id,1,at,at,0,at+5,'words',0,'1',1,'admin_kick',at+60,at+60,?2+?3,at+60 FROM joins",
                params![CHAT, NOW, DAY],
            )?;
            conn.execute_batch(
                "INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at FROM learner_member_features;
                 INSERT INTO bans(chat_id,user_id,banned_at,by_id)
                     SELECT chat_id,user_id,outcome_at,99 FROM learner_member_features;",
            )?;
            conn.execute(
                "WITH users(id) AS (VALUES(42),(43))
                 INSERT INTO learner_member_features(chat_id,user_id,episode,first_post_at,updated_at,expires_at)
                 SELECT ?1,id,1,?2-2*?3,?2-60,?2+31*?3 FROM users",
                params![CHAT, NOW, DAY],
            )?;
            conn.execute_batch(
                "INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
                     SELECT chat_id,user_id,3,updated_at FROM learner_member_features WHERE user_id>=42;",
            )?;
            conn.execute("UPDATE learner_state SET profile_sample_day=?1", [NOW.div_euclid(DAY)])?;
            let key = ensure_chat_key(conn, CHAT, NOW)?;
            conn.execute(
                "INSERT INTO learner_profile_lookups VALUES (?1,?2,'first_post'),(?1,?3,'pointer')",
                params![hashed(&key, b"profile-member", "42"), NOW - DAY, NOW - RETENTION],
            )?;
            conn.execute(
                "UPDATE learner_member_features SET profile_claimed_at=?1,profile_fetched_at=?1,
                     profile_fetch_kind='first_post' WHERE user_id=42",
                [NOW - DAY],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn only_groups_with_a_separate_active_review_destination_can_use_followup_capacity() {
        use crate::config::{JoinRulesMode, ModerationMode};

        let db = fixture().await;
        let admin = Some(-1001234567891);
        for (mode, rules, destination) in [
            (ModerationMode::Shadow, JoinRulesMode::Auto, admin),
            (ModerationMode::Enforce, JoinRulesMode::Shadow, admin),
            (ModerationMode::Confirmed, JoinRulesMode::Auto, None),
            (ModerationMode::Confirmed, JoinRulesMode::Auto, Some(0)),
            (ModerationMode::Enforce, JoinRulesMode::Auto, Some(CHAT)),
        ] {
            let mut config = settings();
            let s = Arc::make_mut(&mut config);
            s.moderation_mode = mode;
            s.join_rules = rules;
            s.admin_chat_id = destination;
            assert!(db.name_control_candidates(config, NOW, 2).await.unwrap().is_empty());
        }
        assert_eq!(
            db.name_control_candidates(settings(), NOW, 1).await.unwrap(),
            [request(42)]
        );
    }

    #[tokio::test]
    async fn followup_excludes_queued_and_next_day_samples_but_not_first_post() {
        let db = fixture().await;
        let other = request(43);
        let sample = Request {
            kind: LookupKind::Sample(NOW.div_euclid(DAY)),
            ..other
        };
        assert!(db.claim_profile(sample, NOW, false).await.unwrap().is_some());
        assert!(db.claim_name_control(other, NOW, 2).await.unwrap());
        assert!(save(&db, other, NOW).await);
        assert!(db.claim_profile(sample, NOW + 3, true).await.unwrap().is_none());
        assert!(
            db.trusted_profile_sample(settings(), NOW + DAY, 2)
                .await
                .unwrap()
                .is_empty()
        );
        let first = Request {
            kind: LookupKind::FirstPost,
            ..other
        };
        assert!(db.claim_profile(first, NOW + DAY, true).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn followup_cannot_finish_on_the_next_utc_day() {
        let db = fixture().await;
        let other = request(43);
        let midnight = (NOW.div_euclid(DAY) + 1) * DAY;
        assert!(db.claim_name_control(other, midnight - 1, 2).await.unwrap());
        assert!(
            !db.save_name_control(other, midnight - 1, midnight, identity(), "1", 1)
                .await
                .unwrap()
        );
        assert_eq!(db.profile_lookup_counts(midnight).await.unwrap(), ([0, 0, 0, 1], 0));
    }

    #[tokio::test]
    async fn first_post_followup_is_independent_and_shares_the_persistent_daily_budget() {
        let db = fixture().await;
        let first = request(42);
        let other = request(43);
        assert!(db.trusted_profile_sample(settings(), NOW, 2).await.unwrap().is_empty());
        assert_eq!(
            db.name_control_candidates(settings(), NOW - 1, 2).await.unwrap(),
            [other]
        );
        assert_eq!(db.name_control_candidates(settings(), NOW, 1).await.unwrap(), [first]);
        assert_eq!(
            db.name_control_candidates(settings(), NOW, 2).await.unwrap(),
            [first, other]
        );
        assert!(!db.claim_name_control(first, NOW + DAY, 2).await.unwrap());
        assert!(!db.claim_name_control(first, NOW - 1, 2).await.unwrap());
        assert!(db.claim_profile(first, NOW, true).await.unwrap().is_none());
        assert!(!save(&db, first, NOW).await);
        assert!(db.claim_name_control(first, NOW, 2).await.unwrap());
        assert!(!db.claim_name_control(first, NOW + 1, 2).await.unwrap());
        db.release_name_control(first, NOW + 1).await.unwrap();
        assert_eq!(db.profile_lookup_counts(NOW).await.unwrap(), ([0, 0, 0, 1], 1));
        db.release_name_control(first, NOW).await.unwrap();
        assert!(!save(&db, first, NOW).await);
        let sample = Request {
            kind: LookupKind::Sample(NOW.div_euclid(DAY)),
            ..other
        };
        assert!(db.claim_profile(sample, NOW, true).await.unwrap().is_some());
        assert_eq!(db.name_control_candidates(settings(), NOW, 2).await.unwrap(), [first]);
        assert!(db.claim_name_control(first, NOW + 1, 2).await.unwrap());
        assert!(!save(&db, first, NOW).await);
        assert!(save(&db, first, NOW + 1).await);
        assert!(!save(&db, first, NOW + 1).await);
        db.release_name_control(first, NOW + 1).await.unwrap();
        assert_eq!(db.profile_lookup_counts(NOW + 2).await.unwrap(), ([0, 0, 0, 2], 2));
        assert!(
            db.name_control_candidates(settings(), NOW + 2, 2)
                .await
                .unwrap()
                .is_empty()
        );
        db.call(|conn| {
            let intact: bool = conn.query_row(
                "SELECT c.name_kind='other' AND c.has_username=1 AND c.photo_bucket='2+' AND c.bio_flags=3
                     AND f.profile_sampled_at IS NULL AND f.profile_claimed_at=?1 AND f.profile_fetch_kind='first_post'
                     AND f.join_profile_fetched_at IS NULL AND f.join_control_profile IS NULL AND f.bio_flags IS NULL
                 FROM learner_name_controls c JOIN learner_member_features f USING(chat_id,user_id,episode)",
                [NOW - DAY],
                |row| row.get(0),
            )?;
            assert!(intact);
            Ok(())
        })
        .await
        .unwrap();
        db.prune_member_features(NOW + 2 + RETENTION).await.unwrap();
        db.call(|conn| {
            assert_eq!(
                conn.query_row("SELECT count(*) FROM learner_name_controls", [], |r| r.get::<_, i64>(0))?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn claimed_followups_recheck_the_current_episode_trust_and_risk_before_saving() {
        for change in [
            "DELETE FROM bans WHERE user_id=5",
            "UPDATE learner_member_features SET is_admin=1 WHERE user_id=42",
            "UPDATE learner_member_features SET left_at=updated_at+60 WHERE user_id=42",
            "UPDATE member_meta SET clean_msgs=1 WHERE user_id=42",
            "UPDATE learner_member_features SET flagged_at=updated_at+60 WHERE user_id=42",
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,updated_at,expires_at)
                SELECT chat_id,user_id,2,updated_at+60,updated_at+60,expires_at FROM learner_member_features WHERE user_id=42",
        ] {
            let db = fixture().await;
            let first = request(42);
            assert!(db.claim_name_control(first, NOW, 2).await.unwrap());
            db.call(move |conn| conn.execute_batch(change)).await.unwrap();
            assert!(!save(&db, first, NOW).await, "{change}");
            db.release_name_control(first, NOW).await.unwrap();
            assert!(!db.claim_name_control(first, NOW + 2, 2).await.unwrap(), "{change}");
        }
    }

    #[tokio::test]
    async fn ordinary_cooldowns_and_support_are_rechecked_at_claim() {
        let db = fixture().await;
        let first = request(42);
        let other = request(43);
        assert!(db.claim_name_control(other, NOW, 1).await.unwrap());
        assert!(!db.claim_name_control(first, NOW, 1).await.unwrap());
        assert!(!db.claim_name_control(other, NOW + 1, 2).await.unwrap());
        assert!(save(&db, other, NOW).await);
        db.call(|conn| {
            let key = ensure_chat_key(conn, CHAT, NOW)?;
            conn.execute(
                "INSERT INTO learner_profile_lookups VALUES (?1,?2,'pointer')",
                params![hashed(&key, b"profile-member", "42"), NOW - 2 * DAY],
            )?;
            conn.execute("DELETE FROM learner_member_features WHERE user_id=43", [])?;
            assert_eq!(
                conn.query_row("SELECT count(*) FROM learner_name_controls", [], |r| r.get::<_, i64>(0))?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
        assert!(!db.claim_name_control(first, NOW + 2, 2).await.unwrap());
        db.call(|conn| {
            conn.execute_batch("DELETE FROM learner_profile_lookups WHERE kind='pointer'; DELETE FROM bans;")
        })
        .await
        .unwrap();
        assert!(
            db.name_control_candidates(settings(), NOW + 2, 2)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!db.claim_name_control(first, NOW + 2, 2).await.unwrap());
    }
}
