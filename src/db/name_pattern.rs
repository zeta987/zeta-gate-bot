//! Review-only combinations of frozen direct joins, checked against independent control observations.

use rusqlite::{Connection, OptionalExtension, params};

use super::feature_rules::{PASS_EPISODE, TRUSTED, passer_eligibility};
use super::{Db, DbError, join_rules::JOIN_PROFILE_MAX_AGE, learner_features::LATEST};
use crate::learner_features::DAY;

pub(super) const GROUP_ANONYMOUS_BOT: i64 = 1_087_968_824;
const WINDOW: i64 = 30 * DAY;
// HAS_BIO is required whenever BIO_DEST or BIO_AD is present. NULL is not an empty bio.
const KNOWN_BIO: &str = "f.join_bio_flags IN (0,1,3,5,7)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NamePattern {
    pub accounts: usize,
    pub caps: bool,
    pub username: bool,
    pub bio: u8,
}

// Before lookup, any single bio bucket may qualify. Never pool different buckets to reach five.
// Start with the outcome time index, then check each removal and its current ban by primary key.
fn support(
    conn: &Connection,
    (chat, user): (i64, i64),
    joined: i64,
    now: i64,
    kind: &str,
    username: bool,
    bio: Option<u8>,
) -> rusqlite::Result<Option<usize>> {
    conn.prepare_cached(&format!(
        "SELECT count(DISTINCT f.user_id)
         FROM learner_member_features f INDEXED BY learner_features_outcome
         CROSS JOIN learner_feature_removals r USING(chat_id,user_id,episode)
         CROSS JOIN bans b USING(chat_id,user_id)
         WHERE f.chat_id=?1 AND f.user_id>0 AND f.user_id<>?2 AND f.is_admin=0
           AND f.outcome='admin_kick' AND f.outcome_at>=?3 AND f.outcome_at<?4
           AND f.direct_gate_at=f.joined_at AND f.direct_gate_at>=?3 AND f.expires_at>?5
           AND f.join_profile_fetched_at BETWEEN f.direct_gate_at
               AND min(f.direct_gate_at+{JOIN_PROFILE_MAX_AGE},f.outcome_at)
           AND f.join_name_kind=?6 AND f.join_has_username=?7 AND f.join_photo_bucket='1'
           AND {KNOWN_BIO} AND (?8 IS NULL OR f.join_bio_flags=?8)
           AND f.actioned_at IS NOT NULL AND f.reversed_at IS NULL AND coalesce(f.native_actor_is_bot,0)=0
           AND r.at=f.outcome_at AND b.banned_at=f.outcome_at AND b.join_rule_id IS NULL
           AND b.by_id>0 AND b.by_id NOT IN (f.user_id,{GROUP_ANONYMOUS_BOT})
           AND NOT EXISTS (SELECT 1 FROM join_rule_hits h
               WHERE h.chat_id=f.chat_id AND h.user_id=f.user_id AND h.action='ban')
           AND NOT EXISTS (SELECT 1 FROM learner_unbans u
               WHERE u.chat_id=f.chat_id AND u.user_id=f.user_id AND u.updated_at>=f.outcome_at)
           AND NOT EXISTS (SELECT 1 FROM learner_feature_reversals v
               WHERE v.chat_id=f.chat_id AND v.user_id=f.user_id AND v.at>=f.outcome_at AND v.min_age=0)
           AND NOT EXISTS (SELECT 1 FROM member_joins j
               WHERE j.chat_id=f.chat_id AND j.user_id=f.user_id AND j.joined_at>f.outcome_at)
           AND NOT EXISTS (SELECT 1 FROM member_meta m
               WHERE m.chat_id=f.chat_id AND m.user_id=f.user_id AND m.approved)
         GROUP BY f.join_bio_flags
         HAVING count(DISTINCT f.user_id)>=5 AND min(f.outcome_at/{DAY})<>max(f.outcome_at/{DAY})"
    ))?
    .query_row(
        params![chat, user, now.saturating_sub(WINDOW), joined, now, kind, username, bio],
        |row| Ok(row.get::<_, i64>(0)? as usize),
    )
    .optional()
}

// Keep the pass row even when clean_at is NULL. A fresh or flagged pass (including a
// moderator release without the verified feature) still vetoes a matching observation.
pub(super) fn control_members_sql() -> String {
    let feedback_only = super::moderation::feedback_only_sql("c");
    format!(
        "WITH passers AS (
             SELECT f.user_id,f.episode,max(s.has_session_risk) AS risk,max(s.decided_at) AS last_pass_at,
                 min(CASE WHEN s.has_session_risk=0 AND ({eligible}) THEN s.decided_at END) AS clean_at
             FROM learner_passer_sessions s JOIN learner_member_features f USING(chat_id,user_id)
             WHERE s.chat_id=?3 AND s.decided_at BETWEEN ?1 AND ?2 AND s.created_at<=s.decided_at
               AND f.episode={PASS_EPISODE}
             GROUP BY f.user_id,f.episode
         ), observations AS (
             SELECT f.user_id,f.episode,coalesce(f.joined_at,member.joined_at,f.requested_at,f.first_post_at) AS start,
                 ({TRUSTED} OR m.join_rule_veteran) AS trusted,p.user_id IS NOT NULL AS passed,
                 coalesce(f.joined_at,member.joined_at) AS current_join,
                 f.first_post_at,f.verified,f.profile_sampled_at,p.clean_at AS pass_at,f.reversed_at,f.native_actor_is_bot,
                 member.user_id IS NOT NULL AS known_member,m.last_clean_at,p.last_pass_at,
                 f.last_post_at,f.msg_flags,f.min_edit_age_bkt,f.edit_count_bkt,
                 (m.clean_msgs>0 AND m.last_clean_at BETWEEN ?1 AND ?2
                    AND m.last_clean_at>=coalesce(f.joined_at,member.joined_at,f.requested_at,f.first_post_at,m.last_clean_at)
                 ) AS credited,
                 (f.flagged_at IS NULL AND f.actioned_at IS NULL AND f.frozen_at IS NULL
                    AND f.direct_gate_raid=0 AND coalesce(p.risk,0)=0
                    AND NOT EXISTS (SELECT 1 FROM learner_feature_removals r
                        WHERE (r.chat_id,r.user_id)=(f.chat_id,f.user_id) AND r.at>=?1)
                    AND NOT EXISTS (SELECT 1 FROM cases c WHERE (c.chat_id,c.user_id)=(f.chat_id,f.user_id)
                        AND NOT {feedback_only}
                        AND (c.created_at>=?1 OR c.decided_at>=?1) AND c.state NOT IN ('legit','undone','deleted_legit'))
                    AND NOT EXISTS (SELECT 1 FROM moderation_mutes mm
                        WHERE (mm.chat_id,mm.user_id)=(f.chat_id,f.user_id))
                    AND NOT EXISTS (SELECT 1 FROM permission_actions a WHERE (a.chat_id,a.user_id)=(f.chat_id,f.user_id)
                        AND a.kind IN ('moderation_hold','moderation_expiry_restore'))
                    AND NOT EXISTS (SELECT 1 FROM learner_reviews v WHERE (v.chat_id,v.user_id)=(f.chat_id,f.user_id)
                        AND (v.created_at>=?1 OR v.last_hit_at>=?1 OR v.sent_at>=?1))
                    AND f.user_id NOT IN (SELECT user_id FROM learner_examples
                        WHERE chat_id=?3 AND created_at>=?1 AND label=1)
                 ) AS clean_history,
                 (f.direct_gate_at=f.joined_at AND m.last_clean_at>p.clean_at) AS posted_after_pass
             FROM learner_member_features f
             LEFT JOIN members member USING(chat_id,user_id)
             LEFT JOIN member_meta m USING(chat_id,user_id)
             LEFT JOIN passers p USING(user_id,episode)
             WHERE f.chat_id=?3 AND f.user_id>0 AND f.user_id<>{GROUP_ANONYMOUS_BOT} AND coalesce(f.is_admin,0)=0
               AND f.left_at IS NULL AND member.source IS NOT 'left' AND f.expires_at>?2 AND f.outcome='none'
               AND f.episode=(SELECT episode FROM learner_member_features
                   WHERE chat_id=f.chat_id AND user_id=f.user_id {LATEST})
               AND (member.joined_at IS NULL OR member.joined_at<=coalesce(f.joined_at,f.first_post_at,m.last_clean_at,0))
               AND NOT EXISTS (SELECT 1 FROM member_joins j WHERE (j.chat_id,j.user_id)=(f.chat_id,f.user_id)
                   AND j.joined_at>coalesce(f.joined_at,f.first_post_at,m.last_clean_at,0))
               AND NOT EXISTS (SELECT 1 FROM member_departures d WHERE (d.chat_id,d.user_id)=(f.chat_id,f.user_id)
                   AND d.left_at>=coalesce(f.joined_at,member.joined_at,f.first_post_at,m.last_clean_at,0))
               AND NOT EXISTS (SELECT 1 FROM bans b WHERE (b.chat_id,b.user_id)=(f.chat_id,f.user_id))
               AND NOT EXISTS (SELECT 1 FROM learner_member_features n
                   WHERE n.chat_id=f.chat_id AND n.user_id=f.user_id AND n.outcome<>'none' AND n.reversed_at IS NULL)
         ), current_members AS (
             SELECT *, credited AND clean_history AS active_clean FROM observations
         )",
        eligible = passer_eligibility(DAY),
    )
}

const ELIGIBLE: &str = "active_clean AND (trusted OR posted_after_pass)";

// ?1 = start of the control window, ?2 = now, ?3 = chat. The sampler verifies live
// membership and role before saving a snapshot, including for old accounts with no join event.
pub(super) fn eligible_members_sql() -> String {
    format!(
        "{} SELECT user_id,episode,coalesce(trusted,0) AS trusted FROM current_members WHERE {ELIGIBLE}",
        control_members_sql()
    )
}

// Each row is one complete observation. Deduplicate only after checking every row for a veto.
fn control_status(
    conn: &Connection,
    chat: i64,
    user: i64,
    now: i64,
    target: Option<(&str, bool, u8)>,
) -> rusqlite::Result<(bool, bool)> {
    conn.prepare_cached(&format!(
        "{members}, samples AS (
             SELECT user_id,episode,profile_sampled_at AS observed_at,
                 json_extract(join_control_profile,'$.name_kind') AS name_kind,
                 json_extract(join_control_profile,'$.has_username') AS has_username,
                 json_extract(join_control_profile,'$.photo_bucket') AS photo_bucket,
                 json_extract(join_control_profile,'$.bio_flags') AS bio_flags
             FROM learner_member_features
             WHERE chat_id=?3 AND profile_fetch_kind='sample' AND profile_sampled_at=profile_fetched_at
               AND json_extract(join_control_profile,'$.identity_at')=profile_sampled_at
             UNION ALL
             SELECT user_id,episode,observed_at,name_kind,has_username,photo_bucket,bio_flags
             FROM learner_name_controls WHERE chat_id=?3
         ), controls AS (
             SELECT f.user_id,p.clean_at IS NOT NULL AS clean,
                 coalesce(m.approved OR m.clean_msgs>=3 OR m.join_rule_veteran,0) AS trusted,
                 (f.join_name_kind=?5 AND f.join_has_username=?6 AND f.join_photo_bucket='1'
                    AND f.join_bio_flags=?7) AS matched
             FROM learner_member_features f
             LEFT JOIN member_meta m USING(chat_id,user_id)
             LEFT JOIN passers p USING(user_id,episode)
             WHERE f.chat_id=?3 AND f.user_id>0 AND f.user_id<>?4 AND f.is_admin=0 AND f.expires_at>?2
               AND (p.user_id IS NOT NULL OR m.approved OR m.clean_msgs>=3 OR m.join_rule_veteran)
               AND f.direct_gate_at=f.joined_at AND f.direct_gate_at BETWEEN ?1 AND ?2
               AND f.join_profile_fetched_at BETWEEN f.direct_gate_at AND min(f.direct_gate_at+{JOIN_PROFILE_MAX_AGE},?2)
               AND f.join_name_kind IN ('words','caps','promo','other') AND f.join_has_username IN (0,1)
               AND f.join_photo_bucket IN ('0','1','2+') AND {KNOWN_BIO} AND f.outcome='none'
               AND NOT EXISTS (SELECT 1 FROM bans b WHERE b.chat_id=f.chat_id AND b.user_id=f.user_id)
               AND NOT EXISTS (SELECT 1 FROM learner_member_features n
                   WHERE n.chat_id=f.chat_id AND n.user_id=f.user_id AND n.outcome<>'none' AND n.reversed_at IS NULL)
             UNION ALL
             SELECT s.user_id,({ELIGIBLE}),c.active_clean AND c.trusted,
                 (s.name_kind=?5 AND s.has_username=?6 AND s.photo_bucket='1' AND s.bio_flags=?7)
             FROM samples s JOIN current_members c USING(user_id,episode)
             WHERE s.user_id<>?4 AND (c.passed OR c.trusted)
               AND s.observed_at BETWEEN ?1 AND ?2 AND (c.start IS NULL OR s.observed_at>=c.start)
               AND s.name_kind IN ('words','caps','promo','other') AND s.has_username IN (0,1)
               AND s.photo_bucket IN ('0','1','2+') AND s.bio_flags IN (0,1,3,5,7)
         )
         SELECT count(DISTINCT user_id) FILTER (WHERE trusted OR clean)>=20
            AND count(DISTINCT user_id) FILTER (WHERE trusted)>=5,
            count(*) FILTER (WHERE matched)>0
         FROM controls",
        members = control_members_sql(),
    ))?
    .query_row(
        params![
            now.saturating_sub(WINDOW), now, chat, user,
            target.map(|t| t.0), target.map(|t| t.1), target.map(|t| t.2)
        ],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

pub(super) fn needs_name_controls(conn: &Connection, chat: i64, now: i64) -> rusqlite::Result<bool> {
    for kind in ["words", "caps"] {
        for username in [false, true] {
            if support(conn, (chat, 0), now, now, kind, username, None)?.is_some() {
                let (enough, _) = control_status(conn, chat, 0, now, None)?;
                return Ok(!enough);
            }
        }
    }
    Ok(false)
}

impl Db {
    pub(crate) async fn has_name_pattern(
        &self,
        chat: i64,
        user: i64,
        joined: i64,
        kind: &str,
        username: bool,
    ) -> Result<bool, DbError> {
        if !matches!(kind, "words" | "caps") {
            return Ok(false);
        }
        let kind = kind.to_owned();
        self.call(move |conn| Ok(support(conn, (chat, user), joined, joined, &kind, username, None)?.is_some()))
            .await
    }

    pub(crate) async fn join_name_pattern(
        &self,
        chat: i64,
        user: i64,
        joined: i64,
        now: i64,
    ) -> Result<Option<NamePattern>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let entrant = tx
                .prepare_cached(&format!(
                "SELECT f.join_name_kind,f.join_has_username,f.join_bio_flags FROM learner_member_features f
                 WHERE f.chat_id=?1 AND f.user_id=?2 AND f.joined_at=?3 AND f.direct_gate_at=?3
                   AND f.is_admin=0 AND f.left_at IS NULL AND f.outcome='none' AND f.expires_at>?4
                   AND f.join_name_kind IN ('words','caps') AND f.join_has_username IN (0,1)
                   AND f.join_photo_bucket='1' AND {KNOWN_BIO}
                   AND f.join_profile_fetched_at BETWEEN ?3 AND min(?3+{JOIN_PROFILE_MAX_AGE},?4)
                   AND f.episode=(SELECT episode FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 {LATEST})"
            ))?
                .query_row(params![chat, user, joined, now], |row| {
                    Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()?;
            let Some((kind, username, bio)) = entrant else {
                return Ok(None);
            };
            let Some(accounts) = support(&tx, (chat, user), joined, now, &kind, username, Some(bio))? else {
                return Ok(None);
            };
            let (enough, veto) = control_status(&tx, chat, user, now, Some((&kind, username, bio)))?;
            Ok((enough && !veto).then_some(NamePattern {
                accounts,
                caps: kind == "caps",
                username,
                bio,
            }))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: i64 = -100111;
    const JOIN: i64 = 40 * DAY;

    // Five independently confirmed kicks on two days, five trusted accounts, fifteen clean passers.
    async fn fixture() -> Db {
        let db = Db::open(":memory:").await.unwrap();
        db.call(|conn| {
            conn.execute(
                "WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM ids WHERE id<25),
                 joins(id,at) AS (
                    SELECT id,?2-?3*(3+(id=5)) FROM ids UNION ALL SELECT 42,?2
                 )
                 INSERT INTO learner_member_features(
                     chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,join_profile_fetched_at,
                     join_name_kind,join_has_username,join_photo_bucket,join_bio_flags,
                     outcome,outcome_at,actioned_at,expires_at,updated_at)
                 SELECT ?1,id,1,at,at,0,at+5,CASE WHEN id BETWEEN 6 AND 25 THEN 'other' ELSE 'words' END,
                     0,'1',1,CASE WHEN id<=5 THEN 'admin_kick' ELSE 'none' END,
                     CASE WHEN id<=5 THEN at+60 END,CASE WHEN id<=5 THEN at+60 END,?2+?3,at+60 FROM joins",
                params![CHAT, JOIN, DAY],
            )?;
            conn.execute_batch(
                "INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at
                     FROM learner_member_features WHERE user_id<=5;
                 INSERT INTO bans(chat_id,user_id,banned_at,by_id)
                     SELECT chat_id,user_id,outcome_at,99 FROM learner_member_features WHERE user_id<=5;
                 INSERT INTO member_meta(chat_id,user_id,approved)
                     SELECT chat_id,user_id,1 FROM learner_member_features WHERE user_id BETWEEN 6 AND 10;
                 INSERT INTO learner_passer_history
                     SELECT chat_id,user_id,joined_at,joined_at+60,0 FROM learner_member_features
                     WHERE user_id BETWEEN 11 AND 25;",
            )
        })
        .await
        .unwrap();
        db
    }

    async fn run(db: &Db, sql: &'static str) {
        db.call(move |conn| conn.execute_batch(sql)).await.unwrap();
    }

    async fn decision(db: &Db) -> Option<NamePattern> {
        db.join_name_pattern(CHAT, 42, JOIN, JOIN + 10).await.unwrap()
    }

    async fn needs_controls(db: &Db) -> bool {
        db.call(|conn| needs_name_controls(conn, CHAT, JOIN + 10))
            .await
            .unwrap()
    }

    // Replace one trusted join with a role-checked follow-up of an active account whose
    // join was never observed. Its other, mutable profile fields deliberately disagree.
    async fn followup() -> Db {
        let db = fixture().await;
        run(
            &db,
            "UPDATE learner_member_features SET joined_at=NULL,direct_gate_at=NULL,is_admin=NULL,
                 first_post_at=updated_at,photo_bucket='1',name_kind='words',has_username=0,bio_flags=1
                 WHERE user_id=6;
             UPDATE member_meta SET approved=0,clean_msgs=3,
                 last_clean_at=(SELECT updated_at FROM learner_member_features WHERE user_id=6) WHERE user_id=6;
             INSERT INTO learner_name_controls
                 SELECT chat_id,user_id,episode,updated_at+100,'other',0,'1',1
                 FROM learner_member_features WHERE user_id=6;",
        )
        .await;
        db
    }

    const SAMPLE: &str = "UPDATE learner_member_features SET profile_fetch_kind='sample',
        profile_fetched_at=updated_at+50,profile_sampled_at=updated_at+50,
        join_control_profile=json_object('identity_at',updated_at+50,'name_kind','words',
            'has_username',0,'photo_bucket','2+','bio_flags',1) WHERE user_id=6";

    #[tokio::test]
    async fn checks_each_snapshot_without_mixing_fields_or_counting_an_account_twice() {
        let db = followup().await;
        run(&db, SAMPLE).await;
        assert!(decision(&db).await.is_some());
        assert!(!needs_controls(&db).await);
        run(
            &db,
            "UPDATE learner_member_features SET join_bio_flags=NULL WHERE user_id=25",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        assert!(needs_controls(&db).await);
        run(
            &db,
            "UPDATE learner_name_controls SET name_kind='words';
             UPDATE learner_member_features SET join_bio_flags=1 WHERE user_id=25;",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        assert!(!needs_controls(&db).await);
        run(
            &db,
            "UPDATE learner_name_controls SET name_kind='other';
             UPDATE learner_member_features SET join_control_profile=json_set(join_control_profile,'$.photo_bucket','1')
                 WHERE user_id=6;",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        run(
            &db,
            "UPDATE learner_member_features SET join_bio_flags=NULL WHERE user_id=25",
        )
        .await;
        assert!(needs_controls(&db).await, "a veto must not hide a shortfall");
        run(&db, "DELETE FROM bans WHERE user_id=1").await;
        assert!(!needs_controls(&db).await, "four removals cannot trigger sampling");
    }

    #[tokio::test]
    async fn accepts_only_a_complete_role_checked_sample_from_one_lookup() {
        let db = followup().await;
        run(&db, "DELETE FROM learner_name_controls").await;
        for change in [
            "profile_fetch_kind='first_post'",
            "profile_sampled_at=profile_fetched_at-1",
            "join_control_profile=json_set(join_control_profile,'$.identity_at',profile_fetched_at-1)",
            "join_control_profile=json_remove(join_control_profile,'$.name_kind')",
            "join_control_profile=json_remove(join_control_profile,'$.has_username')",
            "join_control_profile=json_remove(join_control_profile,'$.photo_bucket')",
            "join_control_profile=json_set(join_control_profile,'$.bio_flags',2)",
            "join_control_profile=json_remove(join_control_profile,'$.bio_flags')",
        ] {
            run(&db, SAMPLE).await;
            assert!(decision(&db).await.is_some());
            db.call(move |conn| {
                conn.execute(
                    &format!("UPDATE learner_member_features SET {change} WHERE user_id=6"),
                    [],
                )
            })
            .await
            .unwrap();
            assert_eq!(decision(&db).await, None, "{change}");
        }
    }

    #[tokio::test]
    async fn neither_the_entrant_nor_another_chat_can_supply_a_control() {
        let db = followup().await;
        run(
            &db,
            "DELETE FROM learner_name_controls;
             INSERT INTO learner_member_features(chat_id,user_id,episode,first_post_at,updated_at,expires_at)
                 SELECT chat_id-1,user_id,episode,first_post_at,updated_at,expires_at
                 FROM learner_member_features WHERE user_id=6;
             INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
                 SELECT chat_id,user_id,3,updated_at-55*(user_id=42) FROM learner_member_features
                 WHERE user_id=42 OR chat_id=-100112;
             INSERT INTO learner_name_controls
                 SELECT chat_id,user_id,episode,updated_at-55*(user_id=42),'other',0,'1',1
                 FROM learner_member_features WHERE user_id=42 OR chat_id=-100112;",
        )
        .await;
        assert_eq!(decision(&db).await, None);
    }

    #[tokio::test]
    async fn rechecks_the_current_episode_activity_and_adverse_evidence() {
        for sql in [
            "UPDATE learner_name_controls SET observed_at=observed_at+4*86400",
            "UPDATE learner_name_controls SET observed_at=observed_at-30*86400",
            "UPDATE learner_member_features SET expires_at=updated_at WHERE user_id=6",
            "UPDATE learner_member_features SET is_admin=1 WHERE user_id=6",
            "UPDATE learner_member_features SET left_at=updated_at WHERE user_id=6",
            "INSERT INTO members(chat_id,user_id,source,updated_at)
                 SELECT chat_id,user_id,'left',updated_at FROM learner_member_features WHERE user_id=6",
            "INSERT INTO members(chat_id,user_id,joined_at,updated_at)
                 SELECT chat_id,user_id,updated_at+120,updated_at FROM learner_member_features WHERE user_id=6",
            "UPDATE learner_member_features SET flagged_at=updated_at WHERE user_id=6",
            "UPDATE learner_member_features SET actioned_at=updated_at WHERE user_id=6",
            "UPDATE learner_member_features SET frozen_at=updated_at WHERE user_id=6",
            "UPDATE member_meta SET last_clean_at=NULL WHERE user_id=6",
            "UPDATE member_meta SET last_clean_at=last_clean_at-31*86400 WHERE user_id=6",
            "INSERT INTO bans(chat_id,user_id,banned_at) SELECT chat_id,user_id,updated_at
                 FROM learner_member_features WHERE user_id=6",
            "INSERT INTO member_joins SELECT chat_id,user_id,updated_at+120
                 FROM learner_member_features WHERE user_id=6",
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,updated_at,expires_at)
                 SELECT chat_id,user_id,2,updated_at+120,updated_at+120,expires_at
                 FROM learner_member_features WHERE user_id=6",
            "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at)
                 SELECT chat_id,user_id,1,1,5,'[]','review','pending',updated_at+120
                 FROM learner_member_features WHERE user_id=6",
        ] {
            let db = followup().await;
            run(&db, sql).await;
            assert_eq!(decision(&db).await, None, "{sql}");
        }
    }

    #[tokio::test]
    async fn a_credited_post_after_a_clean_mature_pass_adds_only_an_ordinary_control() {
        let db = fixture().await;
        run(
            &db,
            "UPDATE learner_member_features SET join_profile_fetched_at=NULL WHERE user_id=11;
             INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
                 SELECT chat_id,user_id,1,decided_at+1 FROM learner_passer_history WHERE user_id=11;
             INSERT INTO learner_name_controls
                 SELECT chat_id,user_id,episode,updated_at+100,'other',0,'1',1
                 FROM learner_member_features WHERE user_id=11;",
        )
        .await;
        assert!(decision(&db).await.is_some());
        run(
            &db,
            "UPDATE member_meta SET approved=0 WHERE user_id=6;
             INSERT INTO learner_passer_history SELECT chat_id,user_id,joined_at,joined_at+60,0
                 FROM learner_member_features WHERE user_id=6;",
        )
        .await;
        assert!(needs_controls(&db).await, "twenty controls but only four trusted");
        run(
            &db,
            "UPDATE member_meta SET approved=1 WHERE user_id=6;
             UPDATE member_meta SET last_clean_at=last_clean_at-1 WHERE user_id=11;",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        run(
            &db,
            "UPDATE member_meta SET last_clean_at=last_clean_at+1 WHERE user_id=11;
             UPDATE learner_passer_history SET has_session_risk=1 WHERE user_id=11;",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        run(
            &db,
            "UPDATE learner_member_features SET join_profile_fetched_at=joined_at+5 WHERE user_id=11;
             UPDATE learner_name_controls SET name_kind='words';
             INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
                 join_profile_fetched_at,join_name_kind,join_has_username,join_photo_bucket,join_bio_flags,
                 updated_at,expires_at)
                 SELECT chat_id,26,1,joined_at,direct_gate_at,0,join_profile_fetched_at,'other',0,'1',1,updated_at,expires_at
                 FROM learner_member_features WHERE user_id=6;
             INSERT INTO member_meta(chat_id,user_id,approved) VALUES(-100111,26,1);",
        )
        .await;
        assert!(!needs_controls(&db).await);
        assert_eq!(decision(&db).await, None, "a risky passer can still veto");
    }

    #[tokio::test]
    async fn requires_distinct_prior_same_chat_removals_across_days_and_rechecks_reversals() {
        let db = fixture().await;
        assert!(db.has_name_pattern(CHAT, 42, JOIN, "words", false).await.unwrap());
        assert!(!db.has_name_pattern(CHAT, 42, JOIN, "words", true).await.unwrap());
        assert!(!db.has_name_pattern(CHAT, 42, JOIN, "caps", false).await.unwrap());
        assert!(!db.has_name_pattern(CHAT, 42, JOIN, "other", false).await.unwrap());
        assert!(!db.has_name_pattern(CHAT - 1, 42, JOIN, "words", false).await.unwrap());
        assert!(!db.has_name_pattern(CHAT, 1, JOIN, "words", false).await.unwrap());
        assert!(
            !db.has_name_pattern(CHAT, 42, JOIN - 3 * DAY, "words", false)
                .await
                .unwrap()
        );
        assert!(
            !db.has_name_pattern(CHAT, 42, JOIN + 27 * DAY, "words", false)
                .await
                .unwrap()
        );
        assert_eq!(
            decision(&db).await,
            Some(NamePattern {
                accounts: 5,
                caps: false,
                username: false,
                bio: 1
            })
        );
        db.capture_join_rule_event(
            CHAT,
            1,
            JOIN + 9,
            crate::learner_features::Event::Reverse { min_age: 0 },
            0,
        )
        .await
        .unwrap();
        assert_eq!(decision(&db).await, None);
    }

    #[tokio::test]
    async fn no_support_from_automatic_unattributed_stale_or_mixed_observations() {
        for sql in [
            "UPDATE bans SET join_rule_id=3 WHERE user_id=5",
            "UPDATE bans SET by_id=NULL WHERE user_id=5",
            "UPDATE learner_feature_removals SET at=at+1 WHERE user_id=5",
            "UPDATE learner_member_features SET join_profile_fetched_at=joined_at+61 WHERE user_id=5",
            "UPDATE learner_member_features SET join_bio_flags=3 WHERE user_id=5",
            "UPDATE learner_member_features SET is_admin=1 WHERE user_id=5",
            "UPDATE learner_member_features SET join_has_username=NULL WHERE user_id=5",
            "DELETE FROM bans WHERE user_id=5",
            "UPDATE learner_member_features SET joined_at=joined_at+86400,direct_gate_at=direct_gate_at+86400,
               join_profile_fetched_at=join_profile_fetched_at+86400,outcome_at=outcome_at+86400 WHERE user_id=5;
             UPDATE bans SET banned_at=banned_at+86400 WHERE user_id=5;
             UPDATE learner_feature_removals SET at=at+86400 WHERE user_id=5;",
        ] {
            let db = fixture().await;
            run(&db, sql).await;
            assert!(
                !db.has_name_pattern(CHAT, 42, JOIN, "words", false).await.unwrap(),
                "{sql}"
            );
        }
    }

    #[tokio::test]
    async fn requires_known_controls_and_a_single_match_or_moderator_release_vetoes() {
        for sql in [
            "UPDATE learner_member_features SET join_bio_flags=NULL WHERE user_id=11",
            "UPDATE learner_member_features SET join_name_kind='words' WHERE user_id=6",
            "UPDATE learner_member_features SET join_name_kind='words' WHERE user_id=11",
            "UPDATE learner_passer_history SET has_session_risk=1 WHERE user_id=11",
            "UPDATE member_meta SET approved=0 WHERE user_id=6;
             INSERT INTO learner_passer_history SELECT chat_id,user_id,joined_at,joined_at+60,0
                FROM learner_member_features WHERE user_id=6;",
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
                 join_profile_fetched_at,join_name_kind,join_has_username,join_photo_bucket,join_bio_flags,
                 updated_at,expires_at)
             SELECT chat_id,41,1,joined_at-30,joined_at-30,0,joined_at-25,'words',0,'1',1,updated_at,expires_at
                FROM learner_member_features WHERE user_id=42;
             INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
             SELECT 'release','direct',chat_id,user_id,'passed',joined_at,joined_at+60,joined_at+35,'admin:99'
                FROM learner_member_features WHERE user_id=41;",
        ] {
            let db = fixture().await;
            run(&db, sql).await;
            assert_eq!(decision(&db).await, None, "{sql}");
        }
    }

    #[tokio::test]
    async fn exact_caps_username_and_bio_buckets_require_a_fresh_single_photo() {
        let db = fixture().await;
        run(
            &db,
            "UPDATE learner_member_features SET join_name_kind='caps',join_has_username=1,join_bio_flags=7
                  WHERE user_id<=5 OR user_id=42",
        )
        .await;
        assert_eq!(
            decision(&db).await,
            Some(NamePattern {
                accounts: 5,
                caps: true,
                username: true,
                bio: 7
            })
        );
        assert_eq!(db.join_name_pattern(CHAT, 42, JOIN, JOIN + 4).await.unwrap(), None);
        for change in [
            "UPDATE learner_member_features SET join_bio_flags=5 WHERE user_id=42",
            "UPDATE learner_member_features SET join_bio_flags=7,join_photo_bucket='2+' WHERE user_id=42",
            "UPDATE learner_member_features SET join_photo_bucket='1',join_profile_fetched_at=NULL WHERE user_id=42",
        ] {
            run(&db, change).await;
            assert_eq!(decision(&db).await, None);
        }
    }
}
