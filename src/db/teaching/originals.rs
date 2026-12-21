//! Owner-only material, outside the matching cache. Each stored copy follows
//! the lifetime of its manual row or its individual removal evidence.

use super::{Connection, Db, DbError, OptionalExtension, Scope, params};
use crate::teaching::Original;

pub(super) fn manual(conn: &Connection, ids: [i64; 2], original: &Original) -> rusqlite::Result<()> {
    let urls = serde_json::to_string(&original.urls).map_err(|_| rusqlite::Error::InvalidQuery)?;
    // A fresh submission can supply missing text for a legacy identity, but
    // never replace an earlier spelling or caption with a later duplicate.
    conn.execute(
        "INSERT INTO teaching_manual_originals(sample_id,kind,body,urls)
         VALUES(?1,?3,?4,?5),(?2,?3,?4,?5) ON CONFLICT(sample_id) DO NOTHING",
        params![ids[0], ids[1], original.kind, original.body, urls],
    )?;
    Ok(())
}

pub(super) fn automatic(
    conn: &Connection,
    id: i64,
    account: &str,
    original: Option<&Original>,
) -> rusqlite::Result<()> {
    if let Some(original) = original {
        let urls = serde_json::to_string(&original.urls).map_err(|_| rusqlite::Error::InvalidQuery)?;
        conn.execute(
            "INSERT INTO teaching_auto_originals(sample_id,account,kind,body,urls)
             VALUES(?,?,?,?,?) ON CONFLICT(sample_id,account) DO UPDATE SET
             kind=excluded.kind,body=excluded.body,urls=excluded.urls",
            params![id, account, original.kind, original.body, urls],
        )?;
    } else {
        // An accepted replacement with no retained text supersedes the old evidence too.
        conn.execute(
            "DELETE FROM teaching_auto_originals WHERE sample_id=? AND account=?",
            params![id, account],
        )?;
    }
    Ok(())
}

impl Db {
    /// Only the current combined list ID can select either half of this material.
    pub(crate) async fn teaching_original(&self, scope: &Scope, id: i64) -> Result<Option<Original>, DbError> {
        let key = scope.key();
        self.call(move |conn| {
            conn.query_row(
                "WITH material AS (
                    SELECT id,command_id,created_at FROM teaching_samples WHERE scope=?1 AND identity=(
                        SELECT identity FROM teaching_samples s WHERE scope=?1 AND id=?2
                        AND NOT EXISTS(SELECT 1 FROM teaching_samples WHERE scope=?1 AND identity=s.identity AND id>?2)
                    )
                 )
                 SELECT kind,body,urls FROM (
                    SELECT o.kind,o.body,o.urls,1 AS manual,m.created_at AS at,m.id,'' AS account
                    FROM material m JOIN teaching_manual_originals o ON o.sample_id=m.id WHERE m.command_id>0
                    UNION ALL
                    SELECT o.kind,o.body,o.urls,0,k.at,m.id,k.account
                    FROM material m JOIN kick_teaching_sources k ON k.sample_id=m.id
                    JOIN teaching_auto_originals o USING(sample_id,account) WHERE m.command_id=0
                 ) ORDER BY manual DESC,at DESC,id DESC,account LIMIT 1",
                params![key, id],
                |row| {
                    let urls =
                        serde_json::from_str(&row.get::<_, String>(2)?).map_err(|_| rusqlite::Error::InvalidQuery)?;
                    Ok(Original {
                        kind: row.get(0)?,
                        body: row.get(1)?,
                        urls,
                    })
                },
            )
            .optional()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Authored;
    use crate::teaching::{Mode, Signature, Submission};

    fn scope() -> Scope {
        Scope {
            admin: -100999,
            chats: vec![-100222, -100111],
        }
    }

    fn submission(body: &str, bio: bool) -> Submission {
        let authored = Authored {
            text: body.into(),
            ..Default::default()
        };
        let signature = Signature::build(b"test", &authored, None, None).unwrap();
        Submission::new(signature, &authored, bio)
    }

    async fn counts(db: &Db) -> (i64, i64) {
        db.call(|conn| {
            conn.query_row(
                "SELECT (SELECT count(*) FROM teaching_manual_originals),(SELECT count(*) FROM teaching_auto_originals)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        }).await.unwrap()
    }

    #[tokio::test]
    async fn current_schema_version_installs_originals_and_only_a_fresh_submission_fills_legacy_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate.db");
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 10)
            .unwrap();
        let db = Db::open(&path).await.unwrap();
        assert!(
            db.call(|conn| conn.pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0)))
                .await
                .unwrap()
        );
        let pool = scope();
        let [(first, _), (id, _)] = db
            .teaching_change()
            .await
            .save_teaching_pair(&pool, 1, 100, submission("@example_seller", false).signature, None)
            .await
            .unwrap()
            .unwrap();
        assert!(db.teaching_original(&pool, id).await.unwrap().is_none());
        assert!(
            db.teaching_change()
                .await
                .save_teaching_pair(&pool, 1, 101, submission("@example_seller", false), None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(counts(&db).await, (0, 0));
        for (command, spelling) in [(2, "@Example_Seller"), (3, "@example_seller")] {
            assert_eq!(
                db.teaching_change()
                    .await
                    .save_teaching_pair(&pool, command, 102, submission(spelling, false), None)
                    .await
                    .unwrap(),
                Some([(first, false), (id, false)])
            );
        }
        db.close().await.unwrap();

        let db = Db::open(&path).await.unwrap();
        assert_eq!(counts(&db).await, (2, 0));
        let original = db.teaching_original(&pool, id).await.unwrap().unwrap();
        assert_eq!(original.kind, "destination");
        assert_eq!(original.body, "@Example_Seller");
        assert_eq!(original.urls, ["@Example_Seller"]);
        assert!(db.teaching_original(&pool, first).await.unwrap().is_none());
        let other = Scope {
            admin: -100333,
            ..pool.clone()
        };
        assert!(db.teaching_original(&other, id).await.unwrap().is_none());
        assert!(
            db.teaching_change()
                .await
                .remove_teaching_pair(&pool, id, 4)
                .await
                .unwrap()
        );
        assert_eq!(counts(&db).await, (0, 0));
        assert!(db.teaching_original(&pool, id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn only_accepted_sources_replace_text_and_unbanning_one_restores_the_other() {
        let db = Db::open(":memory:").await.unwrap();
        let pool = scope();
        let chat = pool.chats[0];
        let body = "招募兼職每天三百元 @example_seller";
        for (user, at, bio) in [(42, 100, true), (43, 110, false)] {
            let job = db.begin_kick_teaching(&pool, chat, user, at).await.unwrap().unwrap();
            assert!(
                db.save_kick_teaching(&pool, job, submission(body, bio), 1.0, at, None)
                    .await
                    .unwrap()
            );
            assert!(
                !db.save_kick_teaching(&pool, job, submission(body, !bio), 1.0, at, None)
                    .await
                    .unwrap()
            );
        }
        let id = db.teaching_samples(&pool).await.unwrap()[0].id;
        assert_eq!(counts(&db).await, (0, 4));
        assert_eq!(db.teaching_original(&pool, id).await.unwrap().unwrap().kind, "text");
        for user in [43, 42] {
            assert!(
                db.teaching_change()
                    .await
                    .change_teaching(&pool, move |conn, _| {
                        super::super::revoke_kick(conn, chat, user, 120, true)
                    })
                    .await
                    .unwrap()
            );
            let original = db.teaching_original(&pool, id).await.unwrap();
            if user == 43 {
                let original = original.unwrap();
                assert_eq!(original.kind, "bio");
                assert_eq!(original.body, body);
                assert_eq!(original.urls, ["@example_seller"]);
                assert_eq!(counts(&db).await, (0, 2));
            } else {
                assert!(original.is_none());
                assert_eq!(counts(&db).await, (0, 0));
            }
        }
    }

    #[tokio::test]
    async fn replacing_one_source_forgets_its_original_until_a_current_writer_supplies_one() {
        let db = Db::open(":memory:").await.unwrap();
        let pool = scope();
        let chat = pool.chats[0];
        let body = "招募兼職每天三百元 @example_seller";
        let other = "招募兼職每週三千元 @example_other";
        for (user, at, bio) in [(43, 100, true), (42, 110, false)] {
            let job = db.begin_kick_teaching(&pool, chat, user, at).await.unwrap().unwrap();
            assert!(
                db.save_independent_teaching(&pool, job, submission(body, bio), 0.9, at, None)
                    .await
                    .unwrap()
            );
            if user == 42 {
                assert!(
                    db.save_independent_teaching(&pool, job, submission(other, false), 0.9, at, None)
                        .await
                        .unwrap()
                );
            }
        }
        let rows = db.teaching_samples(&pool).await.unwrap();
        let (other_id, id) = (rows[0].id, rows[1].id);
        assert_eq!(db.teaching_original(&pool, id).await.unwrap().unwrap().kind, "text");
        db.call(move |conn| {
            // Metadata maintenance is not a replacement. The legacy writer then
            // updates just one observation without providing its current text.
            conn.execute("UPDATE kick_teaching_sources SET rapid_edit=1", [])?;
            assert_eq!(
                conn.execute(
                    "UPDATE kick_teaching_sources SET at=120 WHERE sample_id=? AND at=110",
                    [id]
                )?,
                1
            );
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(counts(&db).await, (0, 2));
        assert_eq!(db.teaching_original(&pool, id).await.unwrap().unwrap().kind, "bio");
        assert_eq!(
            db.teaching_original(&pool, other_id).await.unwrap().unwrap().body,
            other
        );

        for (at, original) in [(130, format!("{body} ")), (140, body.to_owned())] {
            let job = db.begin_kick_teaching(&pool, chat, 42, at).await.unwrap().unwrap();
            assert!(
                db.save_independent_teaching(&pool, job, submission(&original, false), 0.9, at, None)
                    .await
                    .unwrap()
            );
            assert_eq!(counts(&db).await, (0, 3));
            assert_eq!(db.teaching_original(&pool, id).await.unwrap().unwrap().body, original);
        }
    }

    #[tokio::test]
    async fn manual_half_precedes_more_recent_automatic_evidence() {
        let db = Db::open(":memory:").await.unwrap();
        let pool = scope();
        let body = "招募兼職每天三百元 @example_seller";
        let [_, (taught, _)] = db
            .teaching_change()
            .await
            .save_teaching_pair(&pool, 1, 100, submission(body, false), None)
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&pool, Mode::Teach, taught, 2)
                .await
                .unwrap()
        );
        let job = db
            .begin_kick_teaching(&pool, pool.chats[0], 42, 110)
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.save_kick_teaching(&pool, job, submission(body, true), 1.0, 111, None)
                .await
                .unwrap()
        );
        let id = db.teaching_samples(&pool).await.unwrap()[0].id;
        assert!(id > taught);
        assert_eq!(db.teaching_original(&pool, id).await.unwrap().unwrap().kind, "text");
        assert_eq!(counts(&db).await, (1, 1));
        assert!(
            db.teaching_change()
                .await
                .remove_teaching_pair(&pool, id, 3)
                .await
                .unwrap()
        );
        assert_eq!(counts(&db).await, (0, 0));
    }

    #[tokio::test]
    async fn original_write_failure_rolls_back_commands_bio_and_destination() {
        let db = Db::open(":memory:").await.unwrap();
        let pool = scope();
        db.call(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER reject_manual BEFORE INSERT ON teaching_manual_originals
             WHEN EXISTS (SELECT 1 FROM teaching_manual_originals)
             BEGIN SELECT RAISE(ABORT,'manual write rejected'); END;
             CREATE TEMP TRIGGER reject_auto BEFORE INSERT ON teaching_auto_originals
             WHEN NEW.kind='destination'
             BEGIN SELECT RAISE(ABORT,'automatic write rejected'); END;",
            )
        })
        .await
        .unwrap();
        let body = "招募兼職每天三百元 @example_seller";
        assert!(
            db.teaching_change()
                .await
                .save_teaching_pair(&pool, 1, 100, submission(body, false), None)
                .await
                .is_err()
        );
        assert!(!db.seen_teaching_command(pool.admin, 1).await.unwrap());
        let job = db
            .begin_kick_teaching(&pool, pool.chats[0], 42, 110)
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.save_kick_bio(
                &pool,
                job,
                submission(body, true),
                submission("@example_seller", false),
                1.0,
                111
            )
            .await
            .is_err()
        );
        assert_eq!(counts(&db).await, (0, 0));
        assert!(db.teaching_samples(&pool).await.unwrap().is_empty());
    }
}
