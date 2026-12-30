use super::*;
use crate::teaching::{Scope, Signature, Submission};
use serde_json::json;

const CHAT: i64 = -100111;
const NOW: i64 = 40 * DAY + 100;
const OFFER: &str = "星河星際體驗禮包限量供應現在登記即可獲得專屬通行證";
const VARIANT: &str = "星河星際體驗禮包限量供應現在登記即可獲得專屬邀請紀念禮";

fn judge(evidence: &str) -> Reason {
    Reason {
        code: "judge".into(),
        points: 0.0,
        evidence: evidence.into(),
    }
}

fn seed(conn: &Connection, user: i64, at: i64, text: &str, label: i64) -> rusqlite::Result<()> {
    let text = learned::canonical(text);
    let state = if label == 1 { "confirmed" } else { "legit" };
    let message = user * 100 + at.rem_euclid(100);
    conn.execute(
        "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at,decided_by,decided_at)
         VALUES(?1,?2,?3,1,0,'[]','review',?4,?5,99,?5)",
        params![CHAT, user, message, state, at],
    )?;
    let case = conn.last_insert_rowid();
    let data = json!({
        "chat_id": CHAT, "user_id": user, "message_id": message, "revision": 1,
        "reasons": [judge("gemini: 0.95")], "snapshot": json!({"norm":text}).to_string()
    });
    conn.execute(
        "INSERT INTO case_revisions(case_id,revision_data) VALUES(?,?)",
        params![case, data.to_string()],
    )?;
    conn.execute(
        "INSERT INTO learner_examples(case_id,chat_id,user_id,message_id,source,label,created_at,text)
         VALUES(?,?,?,?,'backfill',?,?,?)",
        params![case, CHAT, user, message, label, at, text],
    )?;
    Ok(())
}

async fn trained() -> Db {
    let db = Db::open(":memory:").await.unwrap();
    db.call(|conn| {
        seed(conn, 1, NOW - DAY, OFFER, 1)?;
        seed(conn, 2, NOW - 1, OFFER, 1)?;
        seed(conn, 3, NOW, OFFER, 1)
    })
    .await
    .unwrap();
    db
}

#[tokio::test]
async fn learns_from_history_per_chat_without_self_votes_or_automatic_labels() {
    let db = trained().await;
    assert_eq!(
        db.feedback_message_summary(CHAT, NOW).await.unwrap(),
        Summary {
            rules: 1,
            gemini_positive: 3,
            gemini_negative: 0
        }
    );
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    assert!(
        db.feedback_message_match(CHAT, 9, &OFFER.replace("禮包", "禮。包"), &[], NOW)
            .await
            .unwrap()
    );
    assert!(!db.feedback_message_match(CHAT, 1, OFFER, &[], NOW).await.unwrap());
    assert!(!db.feedback_message_match(-100222, 9, OFFER, &[], NOW).await.unwrap());
    db.call(|conn| {
        seed(conn, 3, NOW - 2, OFFER, 1)?;
        conn.execute_batch(
            "UPDATE cases SET state='learned_ban' WHERE user_id=1;
                            INSERT INTO bans(chat_id,user_id,banned_at,by_id) VALUES(-100111,1,1,99)",
        )
    })
    .await
    .unwrap();
    assert_eq!(db.feedback_message_summary(CHAT, NOW).await.unwrap().gemini_positive, 2);
    assert!(!db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    db.call(|conn| conn.execute_batch("UPDATE cases SET state='open' WHERE user_id=1"))
        .await
        .unwrap();
    assert!(!db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
}

#[tokio::test]
async fn an_existing_gemini_band_only_supports_a_related_message() {
    let db = trained().await;
    let supporting = [judge("gemini: 0.93")];
    assert!(!db.feedback_message_match(CHAT, 9, VARIANT, &[], NOW).await.unwrap());
    assert!(
        db.feedback_message_match(CHAT, 9, VARIANT, &supporting, NOW)
            .await
            .unwrap()
    );
    for score in ["gemini: 0.85", "gemini: 1.20", "gemini: NaN", "openai: 0.94"] {
        assert!(
            !db.feedback_message_match(CHAT, 9, VARIANT, &[judge(score)], NOW)
                .await
                .unwrap()
        );
    }
    assert!(
        !db.feedback_message_match(
            CHAT,
            9,
            "完全無關的問題請問有人知道如何使用官方圖書館系統嗎",
            &supporting,
            NOW
        )
        .await
        .unwrap()
    );
    db.call(|conn| seed(conn, 8, NOW, "這裡分享最近學習模型的心得還有一些問題需要大家解答", -1))
        .await
        .unwrap();
    assert_eq!(db.feedback_message_summary(CHAT, NOW).await.unwrap().gemini_negative, 1);
    assert!(
        !db.feedback_message_match(CHAT, 9, VARIANT, &supporting, NOW)
            .await
            .unwrap()
    );
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
}

#[tokio::test]
async fn a_release_vetoes_even_with_enough_remaining_support_and_expiry_rechecks_days() {
    let db = trained().await;
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    db.call(|conn| {
        seed(conn, 4, NOW - DAY, OFFER, 1)?;
        conn.execute_batch("UPDATE cases SET state='undone' WHERE user_id=2")
    })
    .await
    .unwrap();
    assert_eq!(db.feedback_message_summary(CHAT, NOW).await.unwrap().rules, 0);
    assert!(!db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    let db = trained().await;
    db.call(|conn| seed(conn, 4, NOW - 2, OFFER, 1)).await.unwrap();
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    assert!(
        !db.feedback_message_match(CHAT, 9, OFFER, &[], NOW + 29 * DAY)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn only_an_exact_revision_and_text_can_supply_gemini_evidence() {
    let db = trained().await;
    db.call(|conn| {
        conn.execute_batch(
            "UPDATE case_revisions SET revision_data=json_set(revision_data,'$.revision',2) WHERE case_id=1;
         UPDATE case_revisions SET revision_data=json_set(revision_data,'$.snapshot','{}') WHERE case_id=2;
         UPDATE cases SET message_id=123 WHERE user_id=3",
        )
    })
    .await
    .unwrap();
    assert_eq!(
        db.feedback_message_summary(CHAT, NOW).await.unwrap(),
        Summary::default()
    );
}

#[tokio::test]
async fn explicit_admin_kick_counts_until_reversed_and_pause_overrides_the_cache() {
    let db = trained().await;
    db.call(|conn| {
        conn.execute_batch(
            "UPDATE learner_examples SET source='admin_kick',case_id=NULL WHERE user_id=1;
         INSERT INTO bans(chat_id,user_id,banned_at,by_id) VALUES(-100111,1,1,99)",
        )
    })
    .await
    .unwrap();
    assert_eq!(db.feedback_message_summary(CHAT, NOW).await.unwrap().gemini_positive, 2);
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    db.learner_controls(None, Some(true)).await.unwrap();
    assert!(!db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    db.learner_controls(None, Some(false)).await.unwrap();
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    db.call(|conn| conn.execute_batch("DELETE FROM bans WHERE user_id=1"))
        .await
        .unwrap();
    assert!(!db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
}

#[tokio::test]
async fn short_repetitive_and_hard_negative_text_cannot_create_rules() {
    let db = Db::open(":memory:").await.unwrap();
    db.call(|conn| {
        let hard: String = serde_json::from_str(
            include_str!("../../../data/learner_hard_negatives.txt")
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        for user in 1..=3 {
            for text in ["想問一下", "星河星河星河星河星河星河星河星河星河", &hard] {
                seed(conn, user, NOW - user * DAY, text, 1)?;
            }
        }
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(db.feedback_message_summary(CHAT, NOW).await.unwrap().rules, 0);
}

#[tokio::test]
async fn warm_cache_observes_releases_without_relabelling_the_example() {
    for change in [
        "UPDATE cases SET state='legit' WHERE user_id=1",
        "INSERT INTO member_meta(chat_id,user_id,approved) VALUES(-100111,1,1)",
        "INSERT INTO learner_unbans VALUES(-100111,1,9999999,9999999)",
        "INSERT INTO learner_feature_reversals VALUES(-100111,1,9999999,0)",
    ] {
        let db = trained().await;
        db.call(|conn| seed(conn, 4, NOW - DAY, OFFER, 1)).await.unwrap();
        assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
        db.call(move |conn| conn.execute_batch(change)).await.unwrap();
        assert!(!db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
        let summary = db.feedback_message_summary(CHAT, NOW).await.unwrap();
        assert_eq!((summary.rules, summary.gemini_negative), (0, 0));
    }
}

#[tokio::test]
async fn undo_or_native_unban_veto_the_text_without_training_a_negative_band() {
    for (state, source) in [
        ("undone", "case"),
        ("banned", "native_unban"),
        ("deleted_legit", "case"),
    ] {
        let db = trained().await;
        db.call(move |conn| {
            seed(conn, 4, NOW, "既有紀錄裡的另一段文字已經被撤回勿拿來學習", 1)?;
            conn.execute("UPDATE cases SET state=? WHERE user_id=4", [state])?;
            conn.execute(
                "UPDATE learner_examples SET source=?,label=-1 WHERE user_id=4",
                [source],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let summary = db.feedback_message_summary(CHAT, NOW).await.unwrap();
        assert_eq!((summary.gemini_positive, summary.gemini_negative), (3, 0));
        assert!(
            db.feedback_message_match(CHAT, 9, VARIANT, &[judge("gemini: 0.92")], NOW)
                .await
                .unwrap()
        );
    }
}

fn pool() -> Scope {
    Scope {
        admin: -100999,
        chats: vec![-100222, CHAT],
    }
}

async fn removed(db: &Db, chat: i64, user: i64, at: i64) {
    db.call(move |conn| {
        conn.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,actioned_at,outcome,outcome_at,
                updated_at,expires_at) VALUES(?1,?2,1,?3-500,?3,'admin_kick',?3,?3,?3+2592000)",
            [chat, user, at],
        )?;
        conn.execute("INSERT INTO learner_feature_removals VALUES(?,?,1,?)", [chat, user, at])?;
        conn.execute(
            "INSERT INTO bans(chat_id,user_id,banned_at,by_id) VALUES(?,?,?,99)",
            [chat, user, at],
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

async fn store_post(db: &Db, chat: i64, user: i64, at: i64, bio: bool) {
    let scope = pool();
    let job = db
        .begin_kick_teaching(&scope, chat, user, at - 3)
        .await
        .unwrap()
        .unwrap();
    let authored = Authored {
        text: OFFER.into(),
        ..Default::default()
    };
    let signature = Signature::build(&[3; 32], &authored, None, None).unwrap();
    let submission = Submission::new(signature, &authored, bio);
    assert!(
        db.save_kick_teaching(&scope, job, submission, 0.99, at + 1, None)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn kick_teaching_binds_the_source_chat_survives_restart_and_withdraws_the_pair() {
    let dir = tempfile::tempdir_in("target").unwrap();
    let file = dir.path().join("synthetic.db");
    let db = Db::open(&file).await.unwrap();
    db.call(|conn| {
        super::super::learner_features::ensure_chat_key(conn, -100222, NOW)?;
        Ok(())
    })
    .await
    .unwrap();
    for user in 1..=4 {
        let at = NOW - user * DAY;
        removed(&db, CHAT, user, at).await;
        removed(&db, -100222, user, at).await;
        store_post(&db, CHAT, user, at, user == 4).await;
    }
    assert_eq!(
        db.feedback_message_summary(-100222, NOW).await.unwrap(),
        Summary::default()
    );
    assert_eq!(db.feedback_message_summary(CHAT, NOW).await.unwrap().gemini_positive, 3);
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    assert!(!db.feedback_message_match(CHAT, 1, OFFER, &[], NOW).await.unwrap());
    assert!(!db.feedback_message_match(CHAT, 9, VARIANT, &[], NOW).await.unwrap());
    assert!(
        db.feedback_message_match(CHAT, 9, VARIANT, &[judge("gemini: 0.92")], NOW)
            .await
            .unwrap()
    );
    db.close().await.unwrap();
    let db = Db::open(&file).await.unwrap();
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    let scope = pool();
    let id = db.teaching_list(&scope, 1).await.unwrap().1.pop().unwrap().id;
    assert!(
        db.teaching_change()
            .await
            .remove_teaching_pair(&scope, id, 100)
            .await
            .unwrap()
    );
    assert!(!db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    assert_eq!(
        db.feedback_message_summary(CHAT, NOW).await.unwrap(),
        Summary::default()
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn an_explicit_not_ad_requires_the_retained_review_for_a_gemini_negative() {
    let db = trained().await;
    db.call(|conn| {
        let text = learned::canonical("這裡只是提交另一則無關訊息以供正常使用情境參考");
        let revision = json!({
            "chat_id":CHAT,"message_id":77,"user_id":7,"revision":1,"date":NOW,"digest":"a",
            "reasons":[judge("gemini: 0.98")],"snapshot":json!({"norm":text}).to_string()
        });
        conn.execute(
            "INSERT INTO learner_reviews(chat_id,message_id,user_id,created_at,last_hit_at,revision,revision_date,
             revision_digest,revision_data,state) VALUES(?1,77,7,?2,?2,1,?2,'a',?3,'not_ad')",
            params![CHAT, NOW, revision.to_string()],
        )?;
        conn.execute(
            "INSERT INTO learner_examples(chat_id,user_id,message_id,source,label,created_at,text)
             VALUES(?1,7,77,'not_ad',-1,?2,?3), (?1,8,78,'not_ad',-1,?2,?3)",
            params![CHAT, NOW, text],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(db.feedback_message_summary(CHAT, NOW).await.unwrap().gemini_negative, 1);
    assert!(
        !db.feedback_message_match(CHAT, 9, VARIANT, &[judge("gemini: 0.92")], NOW)
            .await
            .unwrap()
    );
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
}

#[tokio::test]
async fn scores_alone_cannot_vote_and_rejoin_or_missing_evidence_drops_a_kick() {
    let db = Db::open(":memory:").await.unwrap();
    for user in 1..=3 {
        store_post(&db, CHAT, user, NOW - user * DAY, false).await;
    }
    assert_eq!(
        db.feedback_message_summary(CHAT, NOW).await.unwrap(),
        Summary::default()
    );
    for user in 1..=3 {
        removed(&db, CHAT, user, NOW - user * DAY).await;
    }
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    db.call(|conn| {
        conn.execute("INSERT INTO member_joins VALUES(-100111,1,?)", [NOW])?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(!db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    assert_eq!(db.feedback_message_summary(CHAT, NOW).await.unwrap().gemini_positive, 2);
    db.call(|conn| conn.execute_batch("DELETE FROM learner_feature_removals WHERE user_id=2"))
        .await
        .unwrap();
    assert_eq!(db.feedback_message_summary(CHAT, NOW).await.unwrap().gemini_positive, 1);
}

#[tokio::test]
async fn a_sender_cannot_supply_more_than_one_vote_and_future_examples_wait_until_due() {
    let db = Db::open(":memory:").await.unwrap();
    db.call(|conn| {
        seed(conn, 1, NOW - DAY, OFFER, 1)?;
        seed(conn, 1, NOW - DAY + 1, OFFER, 1)?;
        seed(conn, 2, NOW, OFFER, 1)?;
        seed(conn, 3, NOW + 1, OFFER, 1)
    })
    .await
    .unwrap();
    assert!(!db.feedback_message_match(CHAT, 9, OFFER, &[], NOW).await.unwrap());
    assert!(db.feedback_message_match(CHAT, 9, OFFER, &[], NOW + 1).await.unwrap());
}

#[test]
fn ignores_ambiguous_verdicts() {
    assert_eq!(gemini_score(&[judge("gemini: 1.00")]), Some(100));
    assert_eq!(gemini_score(&[judge("gemini: 0.00")]), Some(0));
    assert_eq!(gemini_score(&[judge("gemini: 0.9")]), None);
    assert_eq!(gemini_score(&[judge("gemini: 0.95"), judge("gemini: 0.95")]), None);
    assert_eq!(
        gemini_score(&[
            judge("gemini: 0.95"),
            Reason {
                code: "carrier_only".into(),
                points: 0.0,
                evidence: String::new(),
            }
        ]),
        None
    );
}
