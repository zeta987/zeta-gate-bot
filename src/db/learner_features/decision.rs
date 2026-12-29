//! Local lookups for exact matches. Only human decisions can supply positive evidence.

use rusqlite::{Connection, params};

use super::{Db, DbError, LATEST, ensure_chat_key, hashed};
use crate::db::moderation::CASE_RETENTION;

const MEDIA_DOMAIN: &[u8] = b"message-media";
const JOIN_DOMAIN: &[u8] = b"join-destination";

// Query only existing keys. No shared key or raw identity is needed in the evidence query.
fn pool_hmacs(conn: &Connection, chat: i64, peers: &str, domain: &[u8], identity: &str) -> rusqlite::Result<String> {
    let mut stmt = conn.prepare_cached(
        "SELECT chat_id,secret FROM learner_feature_chat_keys
         WHERE chat_id=?1 OR chat_id IN (SELECT value FROM json_each(?2))",
    )?;
    let mut rows = stmt.query(params![chat, peers])?;
    let mut matches = serde_json::Map::new();
    while let Some(row) = rows.next()? {
        let source: i64 = row.get(0)?;
        let key: Vec<u8> = row.get(1)?;
        matches.insert(source.to_string(), hashed(&key, domain, identity).into());
    }
    Ok(serde_json::Value::Object(matches).to_string())
}

impl Db {
    pub(crate) async fn media_hmac(&self, chat: i64, now: i64, identity: &str) -> Result<String, DbError> {
        let identity = identity.to_owned();
        self.call(move |conn| {
            let key = ensure_chat_key(conn, chat, now)?;
            Ok(hashed(&key, MEDIA_DOMAIN, &identity))
        })
        .await
    }

    pub(crate) async fn remember_join_destination(
        &self,
        chat: i64,
        user: i64,
        joined_at: i64,
        destination: &str,
    ) -> Result<(), DbError> {
        if destination.is_empty() {
            return Ok(());
        }
        let destination = destination.to_owned();
        self.call(move |conn| {
            let key = ensure_chat_key(conn, chat, joined_at)?;
            conn.execute(
                &format!(
                    "UPDATE learner_member_features SET join_destination_hmac=?4
                     WHERE chat_id=?1 AND user_id=?2 AND joined_at=?3 AND is_admin=0
                       AND join_destination_hmac IS NULL AND frozen_at IS NULL AND left_at IS NULL
                       AND outcome_at IS NULL AND reversed_at IS NULL
                       AND episode=(SELECT episode FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 {LATEST})"
                ),
                params![chat, user, joined_at, hashed(&key, JOIN_DOMAIN, &destination)],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn known_join_destination(
        &self,
        chat: i64,
        user: i64,
        before: i64,
        destination: &str,
        peers: &[i64],
    ) -> Result<bool, DbError> {
        if destination.is_empty() {
            return Ok(false);
        }
        let destination = destination.to_owned();
        let peers = serde_json::to_string(peers)?;
        self.call(move |conn| {
            let matches = pool_hmacs(conn, chat, &peers, JOIN_DOMAIN, &destination)?;
            // Keep cleared matches in the cohort so one reversal vetoes even a larger quorum.
            conn.prepare_cached(
                "SELECT count(DISTINCT f.user_id) FILTER (WHERE f.user_id<>?2 AND f.is_admin=0
                    AND f.actioned_at IS NOT NULL AND f.outcome_at>=f.joined_at AND f.outcome_at<?3
                    AND coalesce(f.native_actor_is_bot,0)=0
                    AND EXISTS (SELECT 1 FROM learner_feature_positive_evidence e
                        WHERE (e.chat_id,e.user_id,e.episode)=(f.chat_id,f.user_id,f.episode))
                    AND NOT EXISTS (SELECT 1 FROM join_rule_hits h
                        WHERE h.chat_id=f.chat_id AND h.user_id=f.user_id AND h.action='ban'))>=2
                 AND count(*) FILTER (WHERE f.reversed_at IS NOT NULL OR m.approved=1
                    OR EXISTS (SELECT 1 FROM learner_unbans u
                        WHERE u.chat_id=f.chat_id AND u.user_id=f.user_id AND u.updated_at>=f.joined_at)
                    OR EXISTS (SELECT 1 FROM learner_feature_reversals r
                        WHERE r.chat_id=f.chat_id AND r.user_id=f.user_id AND r.at>=f.joined_at)
                    OR EXISTS (SELECT 1 FROM cases c WHERE c.chat_id=f.chat_id AND c.user_id=f.user_id
                        AND c.state IN ('legit','undone','deleted_legit') AND c.created_at>=f.joined_at)
                    OR EXISTS (SELECT 1 FROM learner_reviews v WHERE v.chat_id=f.chat_id AND v.user_id=f.user_id
                        AND v.state='not_ad' AND v.created_at>=f.joined_at))=0
                 FROM json_each(?1) peer CROSS JOIN learner_member_features f
                   ON f.chat_id=CAST(peer.key AS INTEGER) AND f.join_destination_hmac=peer.value
                 LEFT JOIN member_meta m USING(chat_id,user_id)
                 WHERE f.joined_at<?3 AND f.expires_at>?3",
            )?
            .query_row(params![matches, user, before], |r| r.get(0))
        })
        .await
    }

    // A registry entry can outlive its human support or come from a quorum of
    // provisional votes. A profile ban needs at least one still valid confirmation.
    pub(crate) async fn confirmed_profile_destination(
        &self,
        chat: i64,
        user: i64,
        now: i64,
        destination: &str,
        peers: &[i64],
    ) -> Result<bool, DbError> {
        if destination.is_empty() {
            return Ok(false);
        }
        let destination = destination.to_owned();
        let peers = serde_json::to_string(peers)?;
        self.call(move |conn| {
            conn.prepare_cached(
                "SELECT EXISTS (
                    SELECT 1 FROM destinations d
                    JOIN labels l ON l.chat_id=d.chat_id AND l.kind='destination' AND l.ref_id=d.id
                    JOIN cases c ON c.chat_id=l.chat_id AND c.id=l.case_id
                    LEFT JOIN case_revisions a ON a.case_id=c.id
                    LEFT JOIN revisions r ON (r.chat_id,r.message_id,r.revision)=(c.chat_id,c.message_id,c.revision)
                    WHERE (d.chat_id=?1 OR d.chat_id IN (SELECT value FROM json_each(?2)))
                      AND d.value=?3 AND d.kind IN ('handle','tme') AND d.state='confirmed'
                      AND coalesce(d.last_hit_at,d.created_at)>=?4
                      AND l.state='confirmed' AND l.admin_actor=1 AND l.retracted_at IS NULL
                      AND l.actor_id>0 AND l.actor_id<>c.user_id AND l.created_at BETWEEN c.created_at AND ?5
                      AND c.created_at>=?4 AND c.user_id>0 AND c.user_id<>?6 AND c.message_id>0 AND c.revision>0
                      AND ((c.state='confirmed' AND c.decided_by=l.actor_id AND c.decided_at BETWEEN c.created_at AND ?5)
                        OR (c.state='learned_ban' AND c.action='ban' AND c.decided_by IS NULL AND c.decided_at IS NULL))
                      AND coalesce(a.superseded,0)=0
                      AND CASE WHEN a.revision_data IS NULL THEN r.user_id=c.user_id AND r.sender_chat_id IS NULL
                          ELSE a.revision_data->>'chat_id'=c.chat_id AND a.revision_data->>'message_id'=c.message_id
                           AND a.revision_data->>'revision'=c.revision AND a.revision_data->>'user_id'=c.user_id
                           AND a.revision_data->>'sender_chat_id' IS NULL END
                      AND NOT EXISTS (SELECT 1 FROM learner_unbans u WHERE u.chat_id=c.chat_id AND u.user_id=c.user_id
                          AND max(u.epoch,u.updated_at)>=coalesce(c.decided_at,l.created_at))
                      AND NOT EXISTS (SELECT 1 FROM learner_feature_reversals f
                          WHERE f.chat_id=c.chat_id AND f.user_id=c.user_id AND f.at>=coalesce(c.decided_at,l.created_at))
                      AND NOT EXISTS (SELECT 1 FROM member_meta m
                          WHERE m.chat_id=c.chat_id AND m.user_id=c.user_id AND m.approved=1)
                      AND NOT EXISTS (SELECT 1 FROM cases n WHERE n.chat_id=c.chat_id AND n.message_id=c.message_id
                          AND n.state IN ('legit','undone','deleted_legit'))
                      AND NOT EXISTS (SELECT 1 FROM learner_examples e
                          WHERE e.chat_id=c.chat_id AND e.message_id=c.message_id AND e.label=-1)
                )",
            )?
            .query_row(params![chat, peers, destination, now.saturating_sub(CASE_RETENTION), now, user], |r| r.get(0))
        })
        .await
    }

    pub(crate) async fn confirmed_media(
        &self,
        chat: i64,
        user: i64,
        now: i64,
        identity: &str,
        peers: &[i64],
    ) -> Result<bool, DbError> {
        if identity.is_empty() {
            return Ok(false);
        }
        let identity = identity.to_owned();
        let peers = serde_json::to_string(peers)?;
        self.call(move |conn| {
            let matches = pool_hmacs(conn, chat, &peers, MEDIA_DOMAIN, &identity)?;
            // A retained case always owns its archived revision, even if a live revision
            // with the same number has since appeared. Only stand-alone media can be
            // positive evidence, but a cleared captioned copy still vetoes the match.
            conn.prepare_cached(
                "SELECT count(*) FILTER (WHERE c.state='confirmed' AND c.user_id<>?2
                     AND c.decided_by>0 AND c.decided_by<>c.user_id AND c.decided_at BETWEEN c.created_at AND ?3
                     AND coalesce(a.superseded,0)=0
                     AND EXISTS (SELECT 1 FROM json_each(c.reasons) reason WHERE reason.value->>'code'='media_only')
                     AND (CASE WHEN a.revision_data IS NULL THEN r.snapshot
                               ELSE a.revision_data->>'snapshot' END)->>'norm'='')>0
                 AND count(*) FILTER (WHERE c.state<>'confirmed' OR m.approved=1
                     OR EXISTS (SELECT 1 FROM labels l WHERE l.case_id=c.id AND l.retracted_at IS NOT NULL)
                     OR EXISTS (SELECT 1 FROM learner_examples e
                         WHERE e.chat_id=c.chat_id AND e.message_id=c.message_id AND e.label=-1)
                     OR EXISTS (SELECT 1 FROM learner_unbans u
                         WHERE u.chat_id=c.chat_id AND u.user_id=c.user_id AND u.updated_at>=c.created_at)
                     OR EXISTS (SELECT 1 FROM learner_feature_reversals f
                         WHERE f.chat_id=c.chat_id AND f.user_id=c.user_id AND f.at>=c.created_at))=0
                 FROM json_each(?1) peer CROSS JOIN cases c ON c.chat_id=CAST(peer.key AS INTEGER)
                 LEFT JOIN case_revisions a ON a.case_id=c.id
                 LEFT JOIN revisions r USING(chat_id,message_id,revision)
                 LEFT JOIN member_meta m ON m.chat_id=c.chat_id AND m.user_id=c.user_id
                 WHERE c.created_at BETWEEN ?4 AND ?3 AND c.user_id>0
                   AND c.message_id>0 AND c.revision>0 AND c.state IN ('confirmed','legit','undone','deleted_legit')
                   AND CASE WHEN a.revision_data IS NULL THEN
                       r.user_id=c.user_id AND r.sender_chat_id IS NULL AND r.snapshot->>'media_hmac'=peer.value
                   ELSE a.revision_data->>'chat_id'=c.chat_id AND a.revision_data->>'message_id'=c.message_id
                       AND a.revision_data->>'revision'=c.revision AND a.revision_data->>'user_id'=c.user_id
                       AND a.revision_data->>'sender_chat_id' IS NULL
                       AND (a.revision_data->>'snapshot')->>'media_hmac'=peer.value END",
            )?
            .query_row(params![matches, user, now, now.saturating_sub(CASE_RETENTION)], |r| {
                r.get(0)
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::moderation::{REVISION_RETENTION, Revision};
    use crate::db::registry::RegistrySignal;
    use crate::learner_features::{Event, Identity};
    use crate::moderation::confirmed_learner_case;

    const CHAT: i64 = -100111;
    const OTHER: i64 = -100112;
    const THIRD: i64 = -100113;
    const DEST: &str = "invite:ExampleAbC";
    const MEDIA: &str = "example-file-unique-id";
    const HANDLE: &str = "example_seller";
    const JOIN: Event = Event::Join {
        identity: Identity {
            name_emoji: None,
            script: "latin",
            name_kind: "other",
            styled: false,
            username: false,
            premium: false,
        },
        admin: false,
    };

    async fn join(db: &Db, chat: i64, user: i64, at: i64) {
        db.capture_join_rule_event(chat, user, at, JOIN, 0).await.unwrap();
        db.remember_join_destination(chat, user, at, DEST).await.unwrap();
    }

    #[tokio::test]
    async fn join_destination_needs_two_other_prior_human_outcomes_in_this_chat() {
        let db = Db::open(":memory:").await.unwrap();
        assert!(!db.known_join_destination(CHAT, 3, 100, DEST, &[]).await.unwrap());
        for (chat, user, at) in [(CHAT, 1, 10), (CHAT, 1, 20), (OTHER, 2, 10)] {
            join(&db, chat, user, at).await;
            db.capture_join_rule_event(chat, user, at + 1, Event::Outcome("admin_ban"), 0)
                .await
                .unwrap();
        }
        join(&db, CHAT, 4, 30).await;
        db.capture_join_rule_event(CHAT, 4, 31, Event::NativeBotBan, 0)
            .await
            .unwrap();
        join(&db, CHAT, 2, 40).await;
        db.remember_join_destination(CHAT, 2, 40, "invite:changed")
            .await
            .unwrap();
        assert!(!db.known_join_destination(CHAT, 3, 100, DEST, &[]).await.unwrap());
        db.capture_join_rule_event(CHAT, 2, 45, Event::Outcome("confirmed_ad"), 0)
            .await
            .unwrap();
        assert!(!db.known_join_destination(CHAT, 3, 45, DEST, &[]).await.unwrap());
        assert!(!db.known_join_destination(CHAT, 2, 100, DEST, &[]).await.unwrap());
        assert!(
            !db.known_join_destination(CHAT, 3, 100, "invite:exampleabc", &[])
                .await
                .unwrap()
        );
        assert!(db.known_join_destination(CHAT, 3, 100, DEST, &[]).await.unwrap());
        assert!(
            !db.known_join_destination(CHAT, 3, 100 + CASE_RETENTION, DEST, &[])
                .await
                .unwrap()
        );
        db.capture_join_rule_event(CHAT, 2, 110, Event::Role(true), 0)
            .await
            .unwrap();
        assert!(!db.known_join_destination(CHAT, 3, 120, DEST, &[]).await.unwrap());
    }

    #[tokio::test]
    async fn shared_destinations_count_accounts_once_and_propagate_reversals_only_within_the_pool() {
        let db = Db::open(":memory:").await.unwrap();
        for (chat, user) in [(CHAT, 1), (OTHER, 1), (THIRD, 2)] {
            join(&db, chat, user, 10).await;
            db.capture_join_rule_event(chat, user, 11, Event::Outcome("admin_ban"), 0)
                .await
                .unwrap();
        }
        assert!(!db.known_join_destination(CHAT, 3, 20, DEST, &[OTHER]).await.unwrap());
        let peers = &[OTHER, THIRD];
        assert!(db.known_join_destination(CHAT, 3, 20, DEST, peers).await.unwrap());
        assert!(!db.known_join_destination(CHAT, 2, 20, DEST, peers).await.unwrap());
        db.capture_join_rule_event(OTHER, 1, 21, Event::Reverse { min_age: 0 }, 0)
            .await
            .unwrap();
        assert!(!db.known_join_destination(CHAT, 3, 22, DEST, peers).await.unwrap());
        assert!(db.known_join_destination(CHAT, 3, 22, DEST, &[THIRD]).await.unwrap());
    }

    #[tokio::test]
    async fn a_reversal_vetoes_even_two_remaining_confirmations() {
        let db = Db::open(":memory:").await.unwrap();
        for user in 1..=3 {
            join(&db, CHAT, user, 10).await;
            db.capture_join_rule_event(CHAT, user, 11, Event::Outcome("admin_kick"), 0)
                .await
                .unwrap();
        }
        assert!(db.known_join_destination(CHAT, 4, 20, DEST, &[]).await.unwrap());
        db.capture_join_rule_event(CHAT, 1, 21, Event::Reverse { min_age: 0 }, 0)
            .await
            .unwrap();
        assert!(!db.known_join_destination(CHAT, 4, 22, DEST, &[]).await.unwrap());
    }

    #[tokio::test]
    async fn a_later_outcome_cannot_relabel_an_earlier_join() {
        let db = Db::open(":memory:").await.unwrap();
        join(&db, CHAT, 1, 10).await;
        join(&db, CHAT, 2, 10).await;
        db.capture_join_rule_event(CHAT, 1, 11, Event::Outcome("admin_ban"), 0)
            .await
            .unwrap();
        db.capture_join_rule_event(CHAT, 2, 20, JOIN, 0).await.unwrap();
        db.remember_join_destination(CHAT, 2, 10, DEST).await.unwrap();
        db.capture_join_rule_event(CHAT, 2, 21, Event::Outcome("admin_ban"), 0)
            .await
            .unwrap();
        db.remember_join_destination(CHAT, 2, 20, DEST).await.unwrap();
        assert!(!db.known_join_destination(CHAT, 3, 30, DEST, &[]).await.unwrap());
    }

    fn revision(mac: &str) -> Revision {
        Revision {
            chat_id: CHAT,
            message_id: 10,
            revision: 1,
            user_id: Some(42),
            sender_chat_id: None,
            date: 90,
            edit_date: None,
            digest: "example".into(),
            dense_len: 0,
            destinations: vec![],
            score: 5.0,
            reasons: vec![crate::spam::Reason {
                code: "media_only".into(),
                points: 0.0,
                evidence: String::new(),
            }],
            excerpt: None,
            snapshot: serde_json::json!({"media_hmac": mac, "norm": "", "variants": []}).to_string(),
            lexicon: 0.0,
            non_tenured: true,
        }
    }

    #[tokio::test]
    async fn profile_confirmation_excludes_quorum_automatic_and_misattributed_labels() {
        let db = Db::open(":memory:").await.unwrap();
        for (user, actor, signal) in [
            (1, 0, RegistrySignal::Automatic),
            (2, 7, RegistrySignal::AdminVote),
            (3, 8, RegistrySignal::AdminVote),
            (4, 9, RegistrySignal::AdminConfirmation),
            (5, 7, RegistrySignal::AdminConfirmation),
        ] {
            let mut rev = profile_revision(user);
            if user == 5 {
                rev.user_id = Some(6);
            }
            let case = confirmed_learner_case(&rev, user, 7, 100);
            let id = db.save_observation(&rev, Some(&case)).await.unwrap().unwrap().unwrap();
            db.learn_revision(id, &rev, actor, signal, &Default::default(), 100)
                .await
                .unwrap();
            assert!(
                !db.confirmed_profile_destination(CHAT, 10, 110, HANDLE, &[])
                    .await
                    .unwrap()
            );
        }
    }

    fn profile_revision(user: i64) -> Revision {
        Revision {
            user_id: Some(user),
            message_id: user,
            destinations: vec![crate::spam::Destination {
                kind: crate::spam::DestKind::Handle,
                value: HANDLE.into(),
                is_bot: false,
                framed: false,
            }],
            reasons: vec![],
            snapshot: r#"{"norm":"@example_seller","variants":[]}"#.into(),
            ..revision("")
        }
    }

    #[tokio::test]
    async fn profile_confirmation_rechecks_the_source_after_native_unban_and_keeps_independent_support() {
        let db = Db::open(":memory:").await.unwrap();
        for user in [41, 42] {
            let rev = profile_revision(user);
            let mut case = confirmed_learner_case(&rev, user, 7, 100);
            if user == 41 {
                // A command records the moderator on the label only.
                case.state = "learned_ban".into();
                case.decided_at = None;
                case.decided_by = None;
            }
            let id = db.save_observation(&rev, Some(&case)).await.unwrap().unwrap().unwrap();
            db.learn_revision(id, &rev, 7, RegistrySignal::AdminConfirmation, &Default::default(), 100)
                .await
                .unwrap();
            assert!(
                db.confirmed_profile_destination(OTHER, 1, 110, HANDLE, &[CHAT])
                    .await
                    .unwrap()
            );
            assert!(
                !db.confirmed_profile_destination(OTHER, 1, 110, HANDLE, &[THIRD])
                    .await
                    .unwrap()
            );
            assert!(
                !db.confirmed_profile_destination(CHAT, 1, 110, "example_other", &[])
                    .await
                    .unwrap()
            );
            assert!(
                !db.confirmed_profile_destination(CHAT, 1, 101 + CASE_RETENTION, HANDLE, &[])
                    .await
                    .unwrap()
            );
            if user == 41 {
                assert!(
                    !db.confirmed_profile_destination(CHAT, 41, 110, HANDLE, &[])
                        .await
                        .unwrap()
                );
            } else {
                db.learner_relabel_kicks(CHAT, 41, 120).await.unwrap();
                // A delayed older update cannot make the original confirmation valid again.
                db.learner_relabel_kicks(CHAT, 41, 90).await.unwrap();
                assert!(
                    db.confirmed_profile_destination(OTHER, 1, 130, HANDLE, &[CHAT])
                        .await
                        .unwrap()
                );
                assert!(
                    !db.confirmed_profile_destination(OTHER, 42, 130, HANDLE, &[CHAT])
                        .await
                        .unwrap()
                );
                db.retract_case_labels(id, 140).await.unwrap();
                assert!(
                    !db.confirmed_profile_destination(OTHER, 1, 150, HANDLE, &[CHAT])
                        .await
                        .unwrap()
                );
            }
        }
    }

    #[tokio::test]
    async fn shared_media_recomputes_each_chat_digest_and_a_peer_unban_vetoes_a_local_confirmation() {
        let db = Db::open(":memory:").await.unwrap();
        let mac = db.media_hmac(CHAT, 90, MEDIA).await.unwrap();
        let other_mac = db.media_hmac(OTHER, 90, MEDIA).await.unwrap();
        assert_ne!(mac, other_mac);
        for (chat, user, digest) in [(CHAT, 42, &mac), (OTHER, 43, &other_mac)] {
            let mut rev = revision(digest);
            rev.chat_id = chat;
            rev.user_id = Some(user);
            let mut case = confirmed_learner_case(&rev, user, 7, 100);
            case.reasons.clone_from(&rev.reasons);
            db.save_observation(&rev, Some(&case)).await.unwrap();
        }
        assert!(!db.confirmed_media(THIRD, 1, 110, MEDIA, &[]).await.unwrap());
        assert!(db.confirmed_media(THIRD, 1, 110, MEDIA, &[OTHER]).await.unwrap());
        assert!(!db.confirmed_media(THIRD, 43, 110, MEDIA, &[OTHER]).await.unwrap());
        assert!(db.confirmed_media(CHAT, 1, 110, MEDIA, &[OTHER]).await.unwrap());
        db.learner_relabel_kicks(OTHER, 43, 120).await.unwrap();
        assert!(!db.confirmed_media(CHAT, 1, 130, MEDIA, &[OTHER]).await.unwrap());
        assert!(db.confirmed_media(CHAT, 1, 130, MEDIA, &[THIRD]).await.unwrap());
    }

    #[tokio::test]
    async fn media_requires_an_exact_human_confirmed_revision_and_respects_native_unban() {
        let db = Db::open(":memory:").await.unwrap();
        let mac = db.media_hmac(CHAT, 90, MEDIA).await.unwrap();
        let rev = revision(&mac);
        let mut case = confirmed_learner_case(&rev, 42, 7, 100);
        case.reasons.clone_from(&rev.reasons);
        case.state = "banned".into();
        db.save_observation(&rev, Some(&case)).await.unwrap();
        assert!(!db.confirmed_media(CHAT, 1, 110, MEDIA, &[]).await.unwrap());
        case.state = "confirmed".into();
        case.revision = 2;
        db.create_case(&case).await.unwrap();
        assert!(!db.confirmed_media(CHAT, 1, 110, MEDIA, &[]).await.unwrap());
        case.revision = 1;
        db.create_case(&case).await.unwrap();
        assert!(db.confirmed_media(CHAT, 1, 110, MEDIA, &[]).await.unwrap());
        assert!(!db.confirmed_media(OTHER, 1, 110, MEDIA, &[]).await.unwrap());
        assert!(!db.confirmed_media(CHAT, 42, 110, MEDIA, &[]).await.unwrap());
        assert!(
            !db.confirmed_media(CHAT, 1, 110 + CASE_RETENTION, MEDIA, &[])
                .await
                .unwrap()
        );
        db.learner_relabel_kicks(CHAT, 42, 120).await.unwrap();
        assert!(!db.confirmed_media(CHAT, 1, 130, MEDIA, &[]).await.unwrap());
    }

    #[tokio::test]
    async fn only_a_captionless_media_review_survives_confirmation_and_archival() {
        let db = Db::open(":memory:").await.unwrap();
        let mac = db.media_hmac(CHAT, 90, MEDIA).await.unwrap();
        let mut rev = revision(&mac);
        let mut case = confirmed_learner_case(&rev, 42, 7, 100);
        // A human confirmation of a learned text rule is not a media decision.
        db.create_case_with_revision(&case, &rev).await.unwrap();
        case.reasons.clone_from(&rev.reasons);
        rev.snapshot = serde_json::json!({"media_hmac": mac, "norm": "sale today", "variants": []}).to_string();
        db.create_case_with_revision(&case, &rev).await.unwrap();
        assert!(!db.confirmed_media(CHAT, 1, 110, MEDIA, &[]).await.unwrap());

        let rev = revision(&mac);
        case.state = "open".into();
        case.decided_at = None;
        case.decided_by = None;
        let id = db.save_observation(&rev, Some(&case)).await.unwrap().unwrap().unwrap();
        assert!(db.claim_case(id, "open", "processing", 7, 120).await.unwrap());
        assert!(!db.confirmed_media(CHAT, 1, 120, MEDIA, &[]).await.unwrap());
        assert!(db.claim_case(id, "processing", "confirmed", 7, 121).await.unwrap());
        assert!(!db.confirmed_media(CHAT, 1, 120, MEDIA, &[]).await.unwrap());
        assert!(db.confirmed_media(CHAT, 1, 121, MEDIA, &[]).await.unwrap());
        db.prune(121 + REVISION_RETENTION).await.unwrap();
        assert!(db.revision(CHAT, 10, 1).await.unwrap().is_none());
        assert!(
            db.confirmed_media(CHAT, 1, 100 + CASE_RETENTION, MEDIA, &[])
                .await
                .unwrap()
        );
        assert!(
            !db.confirmed_media(CHAT, 1, 101 + CASE_RETENTION, MEDIA, &[])
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn archived_media_wins_over_reused_revision_numbers_and_cleared_cases_veto() {
        let db = Db::open(":memory:").await.unwrap();
        let mac = db.media_hmac(CHAT, 90, MEDIA).await.unwrap();
        let mut rev = revision(&mac);
        let mut case = confirmed_learner_case(&rev, 42, 7, 100);
        case.reasons.clone_from(&rev.reasons);
        db.create_case_with_revision(&case, &rev).await.unwrap();
        let replacement = db.media_hmac(CHAT, 90, "replacement").await.unwrap();
        rev.snapshot = serde_json::json!({"media_hmac": replacement, "norm": ""}).to_string();
        db.save_revision(&rev).await.unwrap();
        assert!(db.confirmed_media(CHAT, 1, 110, MEDIA, &[]).await.unwrap());
        assert!(!db.confirmed_media(CHAT, 1, 110, "replacement", &[]).await.unwrap());
        case.reasons.clear();
        rev.snapshot = serde_json::json!({"media_hmac": mac, "norm": "ordinary caption"}).to_string();
        for state in ["legit", "undone"] {
            case.state = state.into();
            let id = db.create_case_with_revision(&case, &rev).await.unwrap();
            assert!(!db.confirmed_media(CHAT, 1, 110, MEDIA, &[]).await.unwrap());
            db.claim_case(id, state, "open", 7, 110).await.unwrap();
            assert!(db.confirmed_media(CHAT, 1, 111, MEDIA, &[]).await.unwrap());
        }
    }
}
