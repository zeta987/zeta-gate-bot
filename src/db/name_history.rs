//! Review-only display-name checks. Normalize existing ban names in memory without retaining a new identifier.

use rusqlite::params;

use super::{Db, DbError, feature_rules::PASS_EPISODE, join_rules::JOIN_PROFILE_MAX_AGE, learner_features::LATEST};
use crate::learner_features::{DAY, name};

const GROUP_ANONYMOUS_BOT: i64 = 1_087_968_824;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameMatch {
    Promo,
    Repeated,
    SameAvatar,
    Pattern(super::name_pattern::NamePattern),
}

impl Db {
    pub(crate) async fn has_name_peer(&self, chat: i64, user: i64, joined: i64, name: &str) -> Result<bool, DbError> {
        Ok(self.name_history(chat, user, joined, None, name).await?.0)
    }

    pub(crate) async fn join_name_match(
        &self,
        chat: i64,
        user: i64,
        joined: i64,
        now: i64,
        name: &str,
    ) -> Result<Option<NameMatch>, DbError> {
        let kind = name::classify(name);
        if kind == "promo" {
            return Ok(Some(NameMatch::Promo));
        }
        let exact = self.name_history(chat, user, joined, Some(now), name).await?.1;
        if exact.is_some() || !matches!(kind, "words" | "caps") {
            return Ok(exact);
        }
        Ok(self
            .join_name_pattern(chat, user, joined, now)
            .await?
            .map(NameMatch::Pattern))
    }

    // A preflight (no decision time yet) only asks whether to prioritize the existing join lookup.
    async fn name_history(
        &self,
        chat: i64,
        user: i64,
        joined: i64,
        now: Option<i64>,
        name: &str,
    ) -> Result<(bool, Option<NameMatch>), DbError> {
        let Some(key) = name::key(name) else {
            return Ok((false, None));
        };
        self.call(move |conn| {
            // A partial outcome lookup can leave an older avatar_hmac in the aggregate columns. For a join
            // photo, require one direct session linking the original name to this exact moderator decision.
            // The bot can start the session after Telegram's join time, but never across another membership.
            // The preflight skips both profile comparisons and the session lookup.
            // Drive the capped scan by outcome time. Otherwise SQLite can start with the entire member or ban list.
            let mut statement = conn.prepare_cached(&format!(
                "WITH entrant(avatar) AS (
                    SELECT nullif(join_avatar_hmac,'') FROM learner_member_features
                    WHERE chat_id=?1 AND user_id=?2 AND joined_at=?3 AND direct_gate_at=?3
                      AND is_admin=0 AND left_at IS NULL AND outcome_at IS NULL AND expires_at>?4
                      AND join_photo_bucket IN ('1','2+')
                      AND join_profile_fetched_at BETWEEN ?3 AND min(?3+?5,?4)
                      AND episode=(SELECT episode FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 {LATEST})
                 )
                 SELECT f.user_id,b.name,CASE
                     WHEN NOT ?8 THEN 0
                     WHEN f.avatar_hmac=(SELECT avatar FROM entrant) AND f.profile_fetch_kind='outcome'
                          AND f.profile_fetched_at BETWEEN f.outcome_at AND min(f.outcome_at+60,?3)
                          AND json_extract(f.join_control_profile,'$.photo_bucket') IN ('1','2+')
                          THEN 1
                     WHEN f.join_avatar_hmac=(SELECT avatar FROM entrant)
                          AND f.direct_gate_at=f.joined_at AND f.join_photo_bucket IN ('1','2+')
                          AND f.join_profile_fetched_at BETWEEN f.direct_gate_at AND min(f.direct_gate_at+?5,f.outcome_at)
                          THEN (SELECT count(*)=1 AND min(s.user_name)=b.name FROM sessions s
                                WHERE s.chat_id=f.chat_id AND s.user_id=f.user_id AND s.kind='direct'
                                  AND length(s.sid)>0 AND s.status='failed' AND s.reason='admin:' || b.by_id
                                  AND s.created_at BETWEEN f.direct_gate_at AND min(f.direct_gate_at+?5,s.decided_at)
                                  AND s.decided_at=f.outcome_at AND s.decided_at<=s.expires_at
                                  AND f.episode={PASS_EPISODE} AND (f.left_at IS NULL OR f.left_at>=s.decided_at)
                                  AND NOT EXISTS (SELECT 1 FROM member_joins j
                                      WHERE j.chat_id=f.chat_id AND j.user_id=f.user_id
                                        AND j.joined_at>f.joined_at AND j.joined_at<=s.decided_at)
                                  AND NOT EXISTS (SELECT 1 FROM learner_member_features n
                                      WHERE n.chat_id=f.chat_id AND n.user_id=f.user_id
                                        AND n.joined_at>s.created_at AND n.joined_at<=s.decided_at))
                     ELSE 0 END
                 FROM learner_member_features f INDEXED BY learner_features_outcome
                 CROSS JOIN learner_feature_removals r USING(chat_id,user_id,episode)
                 CROSS JOIN bans b USING(chat_id,user_id)
                 WHERE f.chat_id=?1 AND f.user_id>0 AND f.user_id<>?2 AND f.is_admin=0
                   AND f.outcome='admin_kick' AND f.outcome_at>=?6 AND f.outcome_at<?3
                   AND f.joined_at<=f.outcome_at AND f.actioned_at IS NOT NULL
                   AND r.at=f.outcome_at AND b.banned_at=f.outcome_at AND b.join_rule_id IS NULL
                   AND b.by_id>0 AND b.by_id NOT IN (f.user_id,?7) AND length(trim(b.name))>0
                   AND coalesce(f.native_actor_is_bot,0)=0 AND f.reversed_at IS NULL AND f.expires_at>?4
                   AND NOT EXISTS (SELECT 1 FROM join_rule_hits h
                       WHERE h.chat_id=f.chat_id AND h.user_id=f.user_id AND h.action='ban')
                   AND NOT EXISTS (SELECT 1 FROM learner_unbans u
                       WHERE u.chat_id=f.chat_id AND u.user_id=f.user_id AND u.updated_at>=f.outcome_at)
                   AND NOT EXISTS (SELECT 1 FROM learner_feature_reversals v
                       WHERE v.chat_id=f.chat_id AND v.user_id=f.user_id AND v.at>=f.outcome_at AND v.min_age=0)
                   AND NOT EXISTS (SELECT 1 FROM member_joins j
                       WHERE j.chat_id=f.chat_id AND j.user_id=f.user_id AND j.joined_at>f.outcome_at)
                 ORDER BY f.outcome_at DESC,f.user_id DESC LIMIT 256"
            ))?;
            let mut rows = statement.query(params![
                chat,
                user,
                joined,
                now.unwrap_or(joined),
                JOIN_PROFILE_MAX_AGE,
                joined.saturating_sub(30 * DAY),
                GROUP_ANONYMOUS_BOT,
                now.is_some(),
            ])?;
            let mut first = None;
            let mut same_avatar = false;
            while let Some(row) = rows.next()? {
                if name::key(&row.get::<_, String>(1)?).as_ref() != Some(&key) {
                    continue;
                }
                if now.is_none() {
                    return Ok((true, None));
                }
                let peer = row.get::<_, i64>(0)?;
                if first.is_some_and(|id| id != peer) {
                    return Ok((true, Some(NameMatch::Repeated)));
                }
                first = Some(peer);
                same_avatar |= row.get::<_, bool>(2)?;
            }
            Ok((first.is_some(), same_avatar.then_some(NameMatch::SameAvatar)))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: i64 = -100111;
    const JOIN: i64 = 40 * DAY;
    const NAME: &str = "Blue Sky";

    async fn removed(db: &Db, chat: i64, user: i64, at: i64) {
        db.record_ban(chat, user, "Ｂlue-Sky", None, at, Some(7)).await.unwrap();
        db.call(move |conn| {
            conn.execute(
                "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
                    outcome,outcome_at,actioned_at,expires_at,updated_at)
                 VALUES(?1,?2,1,?3-300,?3-300,0,'admin_kick',?3,?3,?4,?3)",
                params![chat, user, at, JOIN + DAY],
            )?;
            conn.execute(
                "INSERT INTO learner_feature_removals(chat_id,user_id,episode,at) VALUES(?1,?2,1,?3)",
                params![chat, user, at],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn run(db: &Db, sql: &'static str) {
        db.call(move |conn| conn.execute_batch(sql)).await.unwrap();
    }

    async fn decision(db: &Db) -> Option<NameMatch> {
        db.join_name_match(CHAT, 42, JOIN, JOIN + 10, NAME).await.unwrap()
    }

    #[tokio::test]
    async fn promo_needs_no_history() {
        let db = Db::open(":memory:").await.unwrap();
        db.clone().close().await.unwrap();
        assert_eq!(
            db.join_name_match(CHAT, 42, JOIN, JOIN, "黑充渠道").await.unwrap(),
            Some(NameMatch::Promo)
        );
        assert_eq!(db.join_name_match(CHAT, 42, JOIN, JOIN, "42").await.unwrap(), None);
    }

    #[tokio::test]
    async fn distinct_live_removals_only_and_recheck_after_clearance() {
        let db = Db::open(":memory:").await.unwrap();
        removed(&db, CHAT, 42, JOIN - 1).await;
        removed(&db, CHAT - 1, 43, JOIN - 1).await;
        removed(&db, CHAT, 43, JOIN).await;
        removed(&db, CHAT, 44, JOIN - 30 * DAY - 1).await;
        assert!(!db.has_name_peer(CHAT, 42, JOIN, NAME).await.unwrap());
        removed(&db, CHAT, 45, JOIN - 100).await;
        run(
            &db,
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,is_admin,outcome,outcome_at,
                 actioned_at,expires_at,updated_at)
             SELECT chat_id,user_id,2,joined_at,is_admin,outcome,outcome_at,actioned_at,expires_at,updated_at
             FROM learner_member_features WHERE user_id=45;
             INSERT INTO learner_feature_removals SELECT chat_id,user_id,2,at FROM learner_feature_removals
                 WHERE user_id=45;",
        )
        .await;
        assert!(db.has_name_peer(CHAT, 42, JOIN, NAME).await.unwrap());
        assert!(!db.has_name_peer(CHAT, 42, JOIN, "Blue Sky 2").await.unwrap());
        assert_eq!(decision(&db).await, None);
        removed(&db, CHAT, 46, JOIN - 200).await;
        assert_eq!(decision(&db).await, Some(NameMatch::Repeated));
        run(
            &db,
            "UPDATE learner_member_features SET reversed_at=outcome_at+1 WHERE user_id=46",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        db.remove_ban(CHAT, 45).await.unwrap();
        assert!(!db.has_name_peer(CHAT, 42, JOIN, NAME).await.unwrap());
    }

    #[tokio::test]
    async fn require_attributed_unexpired_removal_and_matching_timestamps() {
        let db = Db::open(":memory:").await.unwrap();
        for user in 51..=61 {
            removed(&db, CHAT, user, JOIN - 100).await;
        }
        run(
            &db,
            "UPDATE bans SET by_id=NULL WHERE user_id=51;
             UPDATE bans SET by_id=user_id WHERE user_id=52;
             UPDATE bans SET join_rule_id=3 WHERE user_id=53;
             UPDATE bans SET banned_at=banned_at+1 WHERE user_id=54;
             UPDATE learner_feature_removals SET at=at-1 WHERE user_id=55;
             UPDATE learner_member_features SET is_admin=1 WHERE user_id=56;
             UPDATE learner_member_features SET native_actor_is_bot=1 WHERE user_id=57;
             UPDATE learner_member_features SET expires_at=outcome_at+100 WHERE user_id=58;
             UPDATE learner_member_features SET outcome='confirmed_ad' WHERE user_id=59;
             INSERT INTO learner_unbans SELECT chat_id,user_id,1,banned_at FROM bans WHERE user_id=60;
             INSERT INTO member_joins SELECT chat_id,user_id,banned_at+1 FROM bans WHERE user_id=61;",
        )
        .await;
        assert!(!db.has_name_peer(CHAT, 42, JOIN, NAME).await.unwrap());
    }

    #[tokio::test]
    async fn avatar_must_come_from_a_timely_join_or_observed_outcome_photo() {
        let db = Db::open(":memory:").await.unwrap();
        removed(&db, CHAT, 43, JOIN - 100).await;
        db.call(|conn| {
            conn.execute(
                "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
                     join_profile_fetched_at,join_avatar_hmac,join_photo_bucket,updated_at,expires_at)
                 VALUES(?1,42,1,?2,?2,0,?2+10,'avatar','1',?2+10,?2+1000)",
                params![CHAT, JOIN],
            )?;
            conn.execute_batch(
                "UPDATE learner_member_features SET join_profile_fetched_at=direct_gate_at+180,
                    join_avatar_hmac='avatar',join_photo_bucket='2+' WHERE user_id=43",
            )
        })
        .await
        .unwrap();
        assert_eq!(decision(&db).await, None);
        run(
            &db,
            "INSERT INTO sessions(sid,kind,chat_id,user_id,user_name,status,created_at,expires_at,decided_at,reason)
             SELECT 'gate','direct',chat_id,user_id,'Other Name','failed',joined_at,outcome_at+30,outcome_at,'admin:7'
             FROM learner_member_features WHERE user_id=43",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        run(&db, "UPDATE sessions SET user_name='Ｂlue-Sky',reason='admin:8'").await;
        assert_eq!(decision(&db).await, None);
        run(&db, "UPDATE sessions SET reason='admin:7',created_at=created_at-1").await;
        assert_eq!(decision(&db).await, None);
        run(&db, "UPDATE sessions SET created_at=created_at+1").await;
        assert_eq!(decision(&db).await, Some(NameMatch::SameAvatar));
        run(&db, "UPDATE sessions SET created_at=created_at+5").await;
        assert_eq!(decision(&db).await, Some(NameMatch::SameAvatar));
        assert_eq!(db.join_name_match(CHAT, 42, JOIN, JOIN + 9, NAME).await.unwrap(), None);
        assert_eq!(
            db.join_name_match(CHAT, 42, JOIN + 1, JOIN + 10, NAME).await.unwrap(),
            None
        );
        run(
            &db,
            "INSERT INTO sessions(sid,kind,chat_id,user_id,user_name,status,created_at,expires_at,decided_at,reason)
             SELECT 'duplicate',kind,chat_id,user_id,user_name,status,created_at,expires_at,decided_at,reason
             FROM sessions WHERE sid='gate'",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        run(
            &db,
            "UPDATE sessions SET status='cancelled' WHERE sid='duplicate';
             INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,expires_at,updated_at)
             SELECT chat_id,user_id,2,joined_at+3,expires_at,updated_at FROM learner_member_features WHERE user_id=43",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        run(
            &db,
            "UPDATE learner_member_features SET joined_at=joined_at+5 WHERE user_id=43 AND episode=2",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        run(
            &db,
            "DELETE FROM learner_member_features WHERE user_id=43 AND episode=2;
             INSERT INTO member_joins SELECT chat_id,user_id,joined_at+3 FROM learner_member_features WHERE user_id=43",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        run(
            &db,
            "DELETE FROM member_joins WHERE user_id=43;
             UPDATE learner_member_features SET join_profile_fetched_at=direct_gate_at+181,avatar_hmac='avatar',
                 profile_fetch_kind='outcome',profile_fetched_at=outcome_at+60 WHERE user_id=43",
        )
        .await;
        assert_eq!(decision(&db).await, None);
        run(
            &db,
            "UPDATE sessions SET user_name='Other Name';
             UPDATE learner_member_features SET join_control_profile=json_object('photo_bucket','1') WHERE user_id=43",
        )
        .await;
        assert_eq!(decision(&db).await, Some(NameMatch::SameAvatar));
        run(
            &db,
            "UPDATE learner_member_features SET profile_fetched_at=outcome_at+61 WHERE user_id=43",
        )
        .await;
        assert_eq!(decision(&db).await, None);
    }
}
