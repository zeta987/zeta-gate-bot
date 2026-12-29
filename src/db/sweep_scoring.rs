use std::collections::HashSet;

use rusqlite::{Connection, params};

use super::{Db, DbError};
use crate::learner_features::{BIO_DEST, CHANNEL_DEST, DAY, Identity, Profile};

const ROSTER_LIMIT: usize = 30;
const TRUST_AGE: i64 = 30 * DAY;

pub(crate) const SWEEP_NAME_LATIN: u8 = 1 << 0;
pub(crate) const SWEEP_NAME_STYLED: u8 = 1 << 1;
pub(crate) const SWEEP_BIO_DEST: u8 = 1 << 2;
pub(crate) const SWEEP_CHANNEL_DEST: u8 = 1 << 3;
pub(crate) const SWEEP_CONFIRMED_DEST: u8 = 1 << 4;
pub(crate) const SWEEP_SHARED_AVATAR: u8 = 1 << 5;
pub(crate) const SWEEP_REPEAT_REJECTION: u8 = 1 << 6;
pub(crate) const SWEEP_NAME_PROMO: u8 = 1 << 7;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SweepSignals {
    latin_name: bool,
    styled_name: bool,
    promo_name: bool,
    bio_destination: Option<bool>,
    channel_destination: Option<bool>,
    confirmed_destination: Option<bool>,
    shared_avatar: Option<bool>,
    pub(crate) repeat_rejection: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SweepScore {
    pub score: u8,
    pub flags: u8,
}

impl SweepSignals {
    pub(crate) fn apply_identity(&mut self, identity: &Identity) {
        self.latin_name = matches!(identity.script, "latin_only" | "styled_latin");
        self.styled_name = identity.styled;
        self.promo_name = identity.name_kind == "promo";
    }

    /// Missing fresh evidence clears the corresponding cached signal.
    pub(crate) fn apply_profile(&mut self, profile: &Profile, avatar_match: Option<bool>) {
        self.bio_destination = profile.bio.as_ref().map(|bio| bio.flags & BIO_DEST != 0);
        self.channel_destination = profile.channel_flags.map(|flags| flags & CHANNEL_DEST != 0);
        self.confirmed_destination = if profile.confirmed_signal {
            Some(true)
        } else {
            profile.confirmed
        };
        self.shared_avatar = if profile.photo_bucket == Some("0") {
            Some(false)
        } else {
            avatar_match
        };
    }

    pub(crate) fn score(self) -> Option<SweepScore> {
        let bio = self.bio_destination == Some(true);
        let channel = self.channel_destination == Some(true);
        let confirmed = self.confirmed_destination == Some(true);
        let avatar = self.shared_avatar == Some(true);
        if !confirmed && !avatar && !self.promo_name {
            return None;
        }
        let score = u8::from(self.latin_name || self.styled_name)
            + 2 * u8::from(bio || channel)
            + 4 * u8::from(confirmed)
            + 4 * u8::from(avatar)
            + 4 * u8::from(self.promo_name)
            + u8::from(self.repeat_rejection);
        let flags = [
            (self.latin_name, SWEEP_NAME_LATIN),
            (self.styled_name, SWEEP_NAME_STYLED),
            (self.promo_name, SWEEP_NAME_PROMO),
            (bio, SWEEP_BIO_DEST),
            (channel, SWEEP_CHANNEL_DEST),
            (confirmed, SWEEP_CONFIRMED_DEST),
            (avatar, SWEEP_SHARED_AVATAR),
            (self.repeat_rejection, SWEEP_REPEAT_REJECTION),
        ]
        .into_iter()
        .filter(|(hit, _)| *hit)
        .fold(0, |flags, (_, flag)| flags | flag);
        Some(SweepScore { score, flags })
    }
}

#[derive(Debug)]
pub(crate) struct SweepRosterRow {
    pub user_id: i64,
    pub joined_at: Option<i64>,
    pub generation: i64,
    pub signals: SweepSignals,
}

#[derive(Debug, Default)]
pub(crate) struct SweepRosterPage {
    pub rows: Vec<SweepRosterRow>,
    /// Observed members before filtering, excluding the lookahead row.
    pub(crate) examined: usize,
    /// Cursor over observed members, including rows screened out by the local filters.
    pub next_after: Option<i64>,
}

// Limit the number of observed rows examined even on pages dominated by protected members.
const ROSTER: &str = "
WITH page AS MATERIALIZED (
    SELECT user_id, joined_at, source FROM members
    WHERE chat_id=?1 AND user_id>max(?3,0) AND user_id<=?8 ORDER BY user_id LIMIT ?4
)
SELECT m.user_id,m.joined_at,
       m.source IS NOT 'left'
           AND (m.joined_at IS NULL OR (m.joined_at>?5 AND m.joined_at<=?2))
           AND NOT coalesce(f.is_admin,0)
           AND NOT EXISTS (
               SELECT 1 FROM member_meta t WHERE t.chat_id=?1 AND t.user_id=m.user_id
                 AND (t.approved OR t.clean_msgs>=3)
           ) AND NOT EXISTS (
               SELECT 1 FROM sessions s WHERE s.chat_id=?1 AND s.user_id=m.user_id
                 AND s.status IN ('pending','review')
           ) AS eligible,
       f.left_at IS NULL AND f.reversed_at IS NULL AS active_episode,
       f.name_script IN ('latin_only','styled_latin'), f.name_styled,
       (f.bio_flags & ?6)<>0, (f.pchat_flags & ?7)<>0,
       f.bio_has_confirmed_destination, f.photo_bucket, f.avatar_hmac, coalesce(g.generation,0)
FROM page m
LEFT JOIN member_sweep_generations g ON g.chat_id=?1 AND g.user_id=m.user_id
LEFT JOIN learner_member_features f ON f.chat_id=?1 AND f.user_id=m.user_id AND f.episode=(
    SELECT n.episode FROM learner_member_features n
    WHERE n.chat_id=?1 AND n.user_id=m.user_id AND n.joined_at IS m.joined_at
      AND n.expires_at>?2 AND n.updated_at<=?2
      AND (n.joined_at IS NOT NULL OR n.first_post_at IS NOT NULL)
    ORDER BY coalesce(n.joined_at,n.requested_at,n.first_post_at,n.left_at,n.updated_at) DESC,
             n.episode DESC LIMIT 1
)
ORDER BY m.user_id";

// A finalized not-ad review retains its decision time only if it produced a negative example.
// Treat a finalized clearance with unknown timing as applicable to an in-flight sweep.
pub(super) const CLEARANCE: &str = "
SELECT EXISTS (
    SELECT 1 FROM learner_reviews r WHERE r.chat_id=?1 AND r.user_id=?2 AND r.state='not_ad'
      AND coalesce((
          SELECT e.created_at FROM learner_examples e
          WHERE (e.chat_id,e.message_id,e.user_id)=(r.chat_id,r.message_id,r.user_id)
            AND e.case_id IS NULL AND e.source='not_ad' AND e.label=-1 AND e.created_at>=r.last_hit_at
      ),?3)>=?3
) OR EXISTS (
    SELECT 1 FROM cases c WHERE c.chat_id=?1 AND c.user_id=?2
      AND c.state IN ('legit','undone','deleted_legit') AND coalesce(c.decided_at,?3)>=?3
) OR EXISTS (
    SELECT 1 FROM sessions s WHERE s.chat_id=?1 AND s.user_id=?2
      AND s.status IN ('passed','admitted') AND s.decided_at>=?3
) OR EXISTS (
    SELECT 1 FROM learner_feature_reversals r WHERE r.chat_id=?1 AND r.user_id=?2 AND r.at>=?3 AND r.min_age=0
) OR EXISTS (
    SELECT 1 FROM learner_unbans u WHERE u.chat_id=?1 AND u.user_id=?2 AND u.updated_at>=?3
)";

/// A nomination carries no score. Reuse the same roster filters, including the current
/// episode's admin flag, and honor clearances that predate this particular card.
pub(super) fn nominated_member(
    conn: &Connection,
    chat: i64,
    user: i64,
    now: i64,
) -> rusqlite::Result<Option<(Option<i64>, i64)>> {
    let cleared: bool = conn
        .prepare_cached(CLEARANCE)?
        .query_row(params![chat, user, 0], |row| row.get(0))?;
    if cleared {
        return Ok(None);
    }
    let protected: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM member_meta WHERE chat_id=?1 AND user_id=?2
             AND (join_rule_veteran OR passed_direct OR first_seen<=?3))
          OR EXISTS (SELECT 1 FROM learner_passer_history WHERE chat_id=?1 AND user_id=?2)
          OR EXISTS (SELECT 1 FROM join_rule_exemptions WHERE chat_id=?1 AND user_id=?2 AND until>?4)
          OR EXISTS (SELECT 1 FROM sessions WHERE chat_id=?1 AND user_id=?2 AND status IN ('passed','admitted'))",
        params![chat, user, now.saturating_sub(TRUST_AGE), now],
        |row| row.get(0),
    )?;
    if protected {
        return Ok(None);
    }
    let mut stmt = conn.prepare_cached(ROSTER)?;
    let mut rows = stmt.query(params![
        chat,
        now,
        user.saturating_sub(1),
        1,
        now.saturating_sub(TRUST_AGE),
        BIO_DEST,
        CHANNEL_DEST,
        user,
    ])?;
    let Some(row) = rows.next()? else { return Ok(None) };
    if row.get::<_, i64>(0)? != user || !row.get::<_, bool>(2)? {
        return Ok(None);
    }
    Ok(Some((row.get(1)?, row.get(11)?)))
}

fn avatar_match(conn: &Connection, chat: i64, user: i64, digest: &str, now: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT count(*)=2 FROM (
            SELECT DISTINCT p.user_id FROM learner_member_features p
            WHERE p.chat_id=?1 AND p.avatar_hmac=?2 AND p.user_id>0 AND p.user_id<>?3
              AND p.actioned_at IS NOT NULL AND p.reversed_at IS NULL AND NOT coalesce(p.is_admin,0)
              AND p.outcome_at<=?4 AND p.expires_at>?4 AND p.profile_sampled_at IS NULL
              AND EXISTS (SELECT 1 FROM learner_feature_positive_evidence e
                          WHERE (e.chat_id,e.user_id,e.episode)=(p.chat_id,p.user_id,p.episode))
            LIMIT 2
        )",
    )?
    .query_row(params![chat, digest, user, now], |row| row.get(0))
}

impl Db {
    /// Fix the largest ID for this run while keeping each page's eligibility checks live.
    pub(crate) async fn sweep_roster_upper_bound(&self, chat: i64) -> Result<i64, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT coalesce(max(user_id),0) FROM members WHERE chat_id=?1 AND user_id>0",
                [chat],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn sweep_roster_page(
        &self,
        chat: i64,
        after_user: i64,
        limit: usize,
        now: i64,
        upper: i64,
    ) -> Result<SweepRosterPage, DbError> {
        let limit = limit.min(ROSTER_LIMIT);
        if limit == 0 {
            return Ok(SweepRosterPage::default());
        }
        self.call(move |conn| {
            let mut statement = conn.prepare_cached(ROSTER)?;
            let mut rows = statement.query(params![
                chat,
                now,
                after_user,
                (limit + 1) as i64,
                now.saturating_sub(TRUST_AGE),
                BIO_DEST,
                CHANNEL_DEST,
                upper,
            ])?;
            let mut page = SweepRosterPage::default();
            let mut after = None;
            for _ in 0..limit {
                let Some(row) = rows.next()? else { return Ok(page) };
                let user_id = row.get(0)?;
                after = Some(user_id);
                page.examined += 1;
                if !row.get::<_, bool>(2)? {
                    continue;
                }
                let mut signals = SweepSignals::default();
                if row.get::<_, bool>(3)? {
                    let bucket: Option<String> = row.get(9)?;
                    let digest: Option<String> = row.get(10)?;
                    let shared_avatar = if bucket.as_deref() == Some("0") {
                        Some(false)
                    } else {
                        digest
                            .map(|digest| avatar_match(conn, chat, user_id, &digest, now))
                            .transpose()?
                    };
                    signals = SweepSignals {
                        latin_name: row.get::<_, Option<bool>>(4)?.unwrap_or_default(),
                        styled_name: row.get::<_, Option<bool>>(5)?.unwrap_or_default(),
                        // Only the fresh getChatMember name can qualify on its own.
                        promo_name: false,
                        bio_destination: row.get(6)?,
                        channel_destination: row.get(7)?,
                        confirmed_destination: row.get(8)?,
                        shared_avatar,
                        repeat_rejection: false,
                    };
                }
                page.rows.push(SweepRosterRow {
                    user_id,
                    joined_at: row.get(1)?,
                    generation: row.get(11)?,
                    signals,
                });
            }
            if rows.next()?.is_some() {
                page.next_after = after;
            }
            Ok(page)
        })
        .await
    }

    pub(crate) async fn sweep_has_clearance_since(
        &self,
        chat: i64,
        user: i64,
        created_at: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.prepare_cached(CLEARANCE)?
                .query_row(params![chat, user, created_at], |row| row.get(0))
        })
        .await
    }

    pub(crate) async fn sweep_repeat_rejections(
        &self,
        chat: i64,
        since: i64,
        now: i64,
    ) -> Result<HashSet<i64>, DbError> {
        self.call(move |conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "{} SELECT DISTINCT user_id FROM verification_episodes WHERE chat_id=?3",
                super::feature_rules::VERIFICATION_EPISODES,
            ))?;
            stmt.query_map(params![since, now, chat], |row| row.get(0))?.collect()
        })
        .await
    }

    pub(crate) async fn sweep_avatar_match(
        &self,
        chat: i64,
        user: i64,
        avatar_hmac: &str,
        now: i64,
    ) -> Result<bool, DbError> {
        let avatar_hmac = avatar_hmac.to_owned();
        self.call(move |conn| avatar_match(conn, chat, user, &avatar_hmac, now))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learner_features::Bio;

    const CHAT: i64 = -100;
    const NOW: i64 = 40 * DAY;

    #[tokio::test]
    async fn nominations_respect_history_before_the_card_even_without_a_join_date() {
        let db = Db::open(":memory:").await.unwrap();
        db.call(|conn| {
            for user in 1..=10 {
                conn.execute(
                    "INSERT INTO members(chat_id,user_id,source,updated_at) VALUES(?1,?2,'seen',?3)",
                    params![CHAT, user, NOW],
                )?;
            }
            conn.execute_batch(
                "INSERT INTO member_meta(chat_id,user_id,clean_msgs,approved,join_rule_veteran,passed_direct,first_seen)
                 VALUES (-100,1,3,0,0,0,NULL),(-100,2,0,1,0,0,NULL),(-100,3,0,0,1,0,NULL),
                        (-100,4,0,0,0,1,NULL),(-100,5,0,0,0,0,1);
                 INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at)
                 VALUES ('pending','direct',-100,6,'pending',10,30,NULL),
                        ('admitted','classic',-100,7,'admitted',10,30,20);
                 INSERT INTO learner_passer_history(chat_id,user_id,created_at,decided_at,has_session_risk)
                 VALUES(-100,8,10,20,0);
                 UPDATE members SET source='left' WHERE user_id=9;",
            )?;
            for user in 1..=9 {
                assert_eq!(nominated_member(conn, CHAT, user, NOW)?, None, "user {user}");
            }
            assert_eq!(nominated_member(conn, CHAT, 10, NOW)?, Some((None, 0)));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn name_style_and_unconfirmed_destinations_are_supporting_signals() {
        let mut signals = SweepSignals::default();
        signals.apply_identity(&Identity {
            name_emoji: None,
            script: "styled_latin",
            name_kind: "other",
            styled: true,
            username: false,
            premium: false,
        });
        assert_eq!(signals.score(), None);
        let mut profile = Profile {
            bio: Some(Bio {
                flags: BIO_DEST,
                hmac: None,
            }),
            channel_flags: Some(CHANNEL_DEST),
            ..Default::default()
        };
        signals.apply_profile(&profile, None);
        assert_eq!(signals.score(), None);

        profile.confirmed_signal = true;
        signals.apply_profile(&profile, None);
        assert_eq!(
            signals.score(),
            Some(SweepScore {
                score: 7,
                flags: SWEEP_NAME_LATIN
                    | SWEEP_NAME_STYLED
                    | SWEEP_BIO_DEST
                    | SWEEP_CHANNEL_DEST
                    | SWEEP_CONFIRMED_DEST,
            }),
        );
        signals.apply_profile(&Profile::default(), None);
        assert_eq!(signals.score(), None);
    }

    #[tokio::test]
    async fn roster_bounds_observed_members_and_skips_protected_rows() {
        let db = Db::open(":memory:").await.unwrap();
        assert_eq!(db.sweep_roster_upper_bound(CHAT).await.unwrap(), 0);
        db.call(|conn| {
            conn.execute_batch(
                "INSERT INTO members(chat_id,user_id,joined_at,source,updated_at) VALUES
                    (-100,-1,NULL,'seen',1),(-100,0,NULL,'seen',1),(-100,1,NULL,'seen',1),
                    (-100,2,NULL,'seen',1),(-100,3,1,'join',1),(-100,4,NULL,'left',1),
                    (-100,5,NULL,'seen',1),(-100,6,NULL,'seen',1),(-100,7,NULL,'seen',1),
                    (-101,8,NULL,'seen',1),(-101,99,NULL,'seen',1),(-102,-1,NULL,'seen',1);
                 INSERT INTO member_meta(chat_id,user_id,approved,clean_msgs) VALUES (-100,1,1,0),(-100,2,0,3);
                 INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at)
                    VALUES ('pending','direct',-100,5,'pending',1,2);",
            )?;
            conn.execute(
                "INSERT INTO members(chat_id,user_id,joined_at,source,updated_at) VALUES(?1,8,?2,'join',?2)",
                params![CHAT, NOW - 10],
            )?;
            conn.execute(
                "INSERT INTO learner_member_features
                    (chat_id,user_id,episode,joined_at,first_post_at,is_admin,bio_has_confirmed_destination,expires_at,updated_at)
                 VALUES (?1,6,1,NULL,?2,1,1,?3,?2), (?1,7,1,NULL,?2,0,1,?3,?2),
                        (?1,8,1,?2-1,?2,0,1,?3,?2), (?1,8,2,?2,?2,0,0,?3,?2)",
                params![CHAT, NOW - 10, NOW + 1],
            )?;
            conn.execute_batch(
                "INSERT INTO member_sweep_generations(chat_id,user_id,generation) VALUES (-100,7,12),(-101,8,15)",
            )?;
            Ok(())
        })
        .await
        .unwrap();

        assert_eq!(db.sweep_roster_upper_bound(-102).await.unwrap(), 0);
        let upper = db.sweep_roster_upper_bound(CHAT).await.unwrap();
        assert_eq!(upper, 8);
        let first = db.sweep_roster_page(CHAT, 0, 6, NOW, upper).await.unwrap();
        assert!(first.rows.is_empty());
        assert_eq!(first.examined, 6);
        assert_eq!(first.next_after, Some(6));

        db.call(|conn| {
            conn.execute_batch("INSERT INTO members(chat_id,user_id,source,updated_at) VALUES(-100,9,'seen',1)")
        })
        .await
        .unwrap();
        assert_eq!(db.sweep_roster_upper_bound(CHAT).await.unwrap(), 9);
        let last = db.sweep_roster_page(CHAT, 6, 2, NOW, upper).await.unwrap();
        assert_eq!(last.next_after, None);
        assert_eq!(last.examined, 2);
        assert_eq!(last.rows.len(), 2);
        assert_eq!(last.rows[0].user_id, 7);
        assert_eq!(last.rows[0].joined_at, None);
        assert_eq!(last.rows[0].generation, 12);
        assert_eq!(last.rows[0].signals.score().unwrap().flags, SWEEP_CONFIRMED_DEST);
        assert_eq!(last.rows[1].user_id, 8);
        assert_eq!(last.rows[1].joined_at, Some(NOW - 10));
        assert_eq!(last.rows[1].generation, 0);
        assert_eq!(last.rows[1].signals.score(), None);

        let end = db.sweep_roster_page(CHAT, upper, 6, NOW, upper).await.unwrap();
        assert_eq!(end.examined, 0);
        assert!(end.rows.is_empty());
        assert_eq!(end.next_after, None);
    }

    #[tokio::test]
    async fn clearance_uses_group_and_decision_time_and_protects_undated_verdicts() {
        let db = Db::open(":memory:").await.unwrap();
        db.call(|conn| {
            conn.execute_batch(
                "INSERT INTO learner_reviews
                    (chat_id,message_id,user_id,created_at,last_hit_at,revision,revision_date,revision_digest,state)
                 VALUES (-100,1,1,10,10,1,10,'digest','not_ad'),(-100,2,2,10,10,1,10,'digest','not_ad'),
                        (-100,3,3,10,10,1,10,'digest','not_ad'),(-101,4,4,10,10,1,10,'digest','not_ad');
                 INSERT INTO learner_examples(chat_id,user_id,message_id,source,label,created_at,text)
                 VALUES (-100,1,1,'not_ad',-1,20,'fixture'),(-100,2,2,'not_ad',-1,19,'fixture');
                 INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at,decided_at)
                 VALUES (-100,5,1,1,0,'[]','review','legit',10,20),(-100,6,1,1,0,'[]','review','undone',10,19);
                 INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at)
                 VALUES ('admitted','classic',-100,7,'admitted',10,30,20),('denied','direct',-100,8,'failed',10,30,20);
                 INSERT INTO learner_feature_reversals(chat_id,user_id,at,min_age) VALUES (-100,9,20,0),(-100,10,20,5);
                 INSERT INTO learner_unbans(chat_id,user_id,epoch,updated_at) VALUES (-100,11,21,21);",
            )
        })
        .await
        .unwrap();

        for (user, expected) in (1..=11).zip([true, false, true, false, true, false, true, false, true, false, true]) {
            assert_eq!(
                db.sweep_has_clearance_since(CHAT, user, 20).await.unwrap(),
                expected,
                "user {user}"
            );
        }
    }

    #[tokio::test]
    async fn avatar_evidence_requires_distinct_eligible_other_members_in_the_same_chat() {
        let db = Db::open(":memory:").await.unwrap();
        db.call(|conn| {
            conn.execute(
                "INSERT INTO learner_member_features
                    (chat_id,user_id,episode,avatar_hmac,outcome,outcome_at,actioned_at,reversed_at,expires_at,updated_at)
                 VALUES (?1,1,1,'digest','confirmed_ad',?2,?2,NULL,?3,?2),
                        (?1,1,2,'digest','confirmed_ad',?2,?2,NULL,?3,?2),
                        (?1,2,1,'digest','confirmed_ad',?2,?2,NULL,?3,?2),
                        (?1,2,2,'digest','confirmed_ad',?2,?2,NULL,?3,?2),
                        (?1,3,1,'digest','confirmed_ad',?2,?2,?2,?3,?2),
                        (?1,4,1,'digest','admin_ban',?2,?2,NULL,?3,?2),
                        (?1,5,1,'digest','confirmed_ad',?2,?2,NULL,?2,?2),
                        (?1-1,6,1,'digest','confirmed_ad',?2,?2,NULL,?3,?2)",
                params![CHAT, NOW - 1, NOW + 1],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        assert!(!db.sweep_avatar_match(CHAT, 1, "digest", NOW).await.unwrap());
        db.call(|conn| {
            conn.execute(
                "INSERT INTO learner_feature_removals(chat_id,user_id,episode,at) VALUES(?1,4,1,?2)",
                params![CHAT, NOW - 1],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(db.sweep_avatar_match(CHAT, 1, "digest", NOW).await.unwrap());
    }
}
