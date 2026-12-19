//! Offline maintenance of existing owner examples. Never generate a missing key.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use super::{Db, DbError, Scope, Signature};
use crate::learner_features::hashed;
use crate::model::Authored;
use crate::teaching::Format;
use crate::tg::extract::utf16_slice;

struct Row {
    id: i64,
    command: i64,
    identity: String,
    signature: String,
    owner_command: bool,
}

impl Row {
    fn check(&self, identity: &str, metadata: &Value, template: &str) -> &'static str {
        if !self.owner_command || self.identity != identity {
            return "mismatch";
        }
        // Typed decoding also rejects duplicate known fields. Compare the full
        // object so unknown metadata or different links cannot be discarded.
        let Ok(stored) = serde_json::from_str::<Signature>(&self.signature) else {
            return "mismatch";
        };
        let Ok(mut fields) = serde_json::from_str::<Value>(&self.signature) else {
            return "mismatch";
        };
        let Some(object) = fields.as_object_mut() else {
            return "mismatch";
        };
        object.remove("template");
        if stored.identity() != identity || &fields != metadata {
            return "mismatch";
        }
        match stored.template.as_deref() {
            Some(existing) if existing == template => "already",
            Some(_) => "mismatch",
            None => "matched",
        }
    }
}

fn reconstruct(key: &[u8], mut authored: Authored) -> Option<(Signature, String)> {
    // Accept only visible Telegram URL ranges. Hidden targets and reply metadata
    // have no place in an operator-supplied reconstruction.
    if authored.entities.len() > 100 || authored.quote_text.is_some() || authored.contact_user_id.is_some() {
        return None;
    }
    let mut end = 0;
    for entity in &authored.entities {
        if entity.kind != "url" || entity.url.is_some() || entity.user_id.is_some() || entity.offset < end {
            return None;
        }
        let label = utf16_slice(&authored.text, entity.offset, entity.length)?;
        if !label.contains('.') || label.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        end = entity.offset.checked_add(entity.length)?;
    }
    let mut built = Signature::build(key, &authored, None, None)?;
    if built.format != Format::Text {
        return None;
    }
    // Entity boundaries can suppress a bare domain that a plain-text bio
    // would recognize. Never give such a reconstruction matching authority.
    if !authored.entities.is_empty() && built.has_active_template() {
        authored.entities.clear();
        let plain = Signature::build(key, &authored, None, None)?;
        if serde_json::to_value(&built).ok()? != serde_json::to_value(&plain).ok()? {
            let digest = hashed(key, b"manual-template-entity-inactive-v1", built.template.as_deref()?);
            built.template = Some(format!("inactive-v1:{digest}"));
        }
    }
    let template = built.template.take()?;
    Some((built, template))
}

fn backfill(
    conn: &Connection,
    pool: &str,
    admin: i64,
    originals: Vec<(i64, Authored)>,
    apply: bool,
) -> rusqlite::Result<Vec<(i64, String)>> {
    let key: Option<Vec<u8>> = conn
        .query_row(
            "SELECT secret FROM learner_feature_chat_keys WHERE chat_id=? AND length(secret)=32",
            [admin],
            |row| row.get(0),
        )
        .optional()?;
    // A pair may have been saved by separate commands. Resolve the supplied
    // command in this scope first, then consider only its exact sibling.
    let mut select = conn.prepare_cached(
        "SELECT s.id,s.command_id,s.identity,s.signature,
                EXISTS(SELECT 1 FROM teaching_commands c WHERE c.admin=?3 AND c.command_id=s.command_id
                       AND (c.sample_id IS NULL OR c.sample_id=s.id))
         FROM teaching_samples s WHERE s.scope=?1 AND s.command_id>0 AND s.identity IN (
             SELECT identity FROM teaching_samples WHERE scope=?1 AND command_id=?2)
         ORDER BY s.id",
    )?;
    let mut report = Vec::new();
    for (command, authored) in originals {
        if command <= 0 {
            report.push((0, "ineligible".into()));
            continue;
        }
        let rows = select
            .query_map(params![pool, command, admin], |row| {
                Ok(Row {
                    id: row.get(0)?,
                    command: row.get(1)?,
                    identity: row.get(2)?,
                    signature: row.get(3)?,
                    owner_command: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            report.push((0, "missing".into()));
            continue;
        }
        let original = key.as_deref().and_then(|key| reconstruct(key, authored));
        let Some((original, template)) = original else {
            report.extend(
                rows.iter()
                    .filter(|r| r.command == command)
                    .map(|r| (r.id, "ineligible".into())),
            );
            continue;
        };
        let identity = original.identity();
        let metadata = serde_json::to_value(&original).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let checked: Vec<_> = rows
            .iter()
            .map(|row| row.check(&identity, &metadata, &template))
            .collect();
        let verified = rows
            .iter()
            .zip(&checked)
            .any(|(row, status)| row.command == command && matches!(*status, "matched" | "already"));
        for (row, mut status) in rows.iter().zip(checked) {
            if !verified && row.command != command {
                continue;
            }
            if apply && status == "matched" {
                let changed = conn.execute(
                    "UPDATE teaching_samples SET signature=json_set(signature,'$.template',?1)
                     WHERE id=?2 AND scope=?3 AND identity=?4 AND command_id=?5 AND signature=?6
                       AND json_extract(signature,'$.template') IS NULL",
                    params![template, row.id, pool, identity, row.command, row.signature],
                )?;
                if changed != 1 {
                    return Err(rusqlite::Error::QueryReturnedNoRows);
                }
                status = "updated";
            }
            report.push((row.id, status.to_owned()));
        }
    }
    Ok(report)
}

impl Db {
    pub(crate) async fn backfill_teaching_templates(
        &self,
        scope: &Scope,
        originals: Vec<(i64, Authored)>,
        apply: bool,
    ) -> Result<Vec<(i64, String)>, DbError> {
        let admin = scope.admin;
        if apply {
            self.teaching_change()
                .await
                .change_teaching(scope, move |conn, pool| backfill(conn, pool, admin, originals, true))
                .await
        } else {
            let pool = scope.key();
            self.call(move |conn| {
                let tx = conn.transaction()?;
                let results = backfill(&tx, &pool, admin, originals, false)?;
                tx.commit()?;
                Ok(results)
            })
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TextEntity;
    use crate::teaching::Mode;
    use std::sync::Arc;

    const BODY: &str = "招募兼職每天三百元 https://example.org/apply";

    fn plain(text: &str) -> Authored {
        Authored {
            text: text.into(),
            ..Default::default()
        }
    }

    fn visible(text: &str, label: &str) -> TextEntity {
        let (prefix, _) = text.split_once(label).unwrap();
        TextEntity {
            kind: "url".into(),
            offset: prefix.encode_utf16().count(),
            length: label.encode_utf16().count(),
            ..Default::default()
        }
    }

    fn scope() -> Scope {
        Scope {
            admin: -100999,
            chats: vec![-100222, -100111],
        }
    }

    async fn legacy(db: &Db, text: &str) -> Signature {
        let key = db.teaching_key(&scope(), 90).await.unwrap();
        let mut signature = Signature::build(
            &key,
            &Authored {
                text: text.into(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        signature.template = None;
        signature
    }

    async fn run(db: &Db, command: i64, text: &str, apply: bool) -> Vec<(i64, String)> {
        db.backfill_teaching_templates(&scope(), vec![(command, plain(text))], apply)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn historical_url_boundaries_are_verified_for_both_modes_and_can_only_archive_a_route_disagreement() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let key = db.teaching_key(&scope, 90).await.unwrap();
        let first = "招募兼職每天三百元：example.org";
        let second = "https://example.com/apply";
        let text = format!("💡 {first} {second}");
        let mut original = plain(&text);
        original.entities = vec![visible(&text, first), visible(&text, second)];
        assert_eq!(crate::teaching::destinations(&original), [second]);
        assert_eq!(crate::teaching::destinations(&plain(&text)).len(), 2);
        let mut old = Signature::build(&key, &original, None, None).unwrap();
        old.template = None;
        let [(blocked, _), (taught, _)] = db
            .teaching_change()
            .await
            .save_teaching_pair(&scope, 7, 91, old.clone(), Some(0.99))
            .await
            .unwrap()
            .unwrap();
        let pair = |state: &str| vec![(blocked, state.to_owned()), (taught, state.to_owned())];
        let check = async |input, apply| {
            db.backfill_teaching_templates(&scope, vec![(7, input)], apply)
                .await
                .unwrap()
        };
        assert_eq!(check(plain(&text), true).await, pair("mismatch"));
        let mut wrong = original.clone();
        wrong.entities[0] = visible(&text, "example.org");
        assert_eq!(check(wrong, true).await, pair("mismatch"));
        let mut hidden = original.clone();
        hidden.entities.push(TextEntity {
            kind: "text_link".into(),
            offset: 3,
            length: 2,
            url: Some("https://example.org/hidden".into()),
            ..Default::default()
        });
        assert_eq!(check(hidden, true).await, pair("ineligible"));
        let mut overlap = original.clone();
        overlap.entities.insert(1, visible(&text, "example.org"));
        assert_eq!(check(overlap, true).await, pair("ineligible"));
        let mut invalid = original.clone();
        invalid.entities[0].offset = 1; // Inside the initial surrogate pair.
        assert_eq!(check(invalid, true).await, pair("ineligible"));
        assert_eq!(check(original.clone(), false).await, pair("matched"));
        assert!(
            db.teaching_samples(&scope)
                .await
                .unwrap()
                .iter()
                .all(|sample| sample.signature.template.is_none())
        );
        assert_eq!(check(original.clone(), true).await, pair("updated"));
        assert_eq!(check(original, true).await, pair("already"));
        let rows = db.teaching_samples(&scope).await.unwrap();
        for row in rows.iter() {
            let mut actual = row.signature.clone();
            assert!(!actual.has_active_template());
            assert!(actual.template.take().unwrap().starts_with("inactive-v1:"));
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(&old).unwrap()
            );
        }
    }

    #[test]
    fn agreeing_visible_url_preserves_the_generator_and_rejects_embedded_targets() {
        let mut authored = plain(BODY);
        authored.entities.push(visible(BODY, "https://example.org/apply"));
        let generated = Signature::build(b"fixture", &authored, None, None).unwrap();
        assert!(generated.has_active_template());
        let (metadata, template) = reconstruct(b"fixture", authored.clone()).unwrap();
        assert_eq!(metadata.identity(), generated.identity());
        assert_eq!(Some(template), generated.template);
        authored.entities[0].url = Some("https://example.com".into());
        assert!(reconstruct(b"fixture", authored).is_none());
    }

    #[tokio::test]
    async fn dry_run_and_cross_connection_backfill_preserve_separate_original_commands_and_cache_consistency() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("example.sqlite");
        let bot = Db::open(&path).await.unwrap();
        let scope = scope();
        let old = legacy(&bot, BODY).await;
        let identity = old.identity();
        let save = async |mode, command, score| {
            bot.teaching_change()
                .await
                .save_teaching(&scope, mode, command, 91, old.clone(), score)
                .await
                .unwrap()
                .unwrap()
                .0
        };
        let blocked = save(Mode::Blacklist, 7, None).await;
        let taught = save(Mode::Teach, 8, Some(0.99)).await;
        let cached = bot.teaching_samples(&scope).await.unwrap();
        assert!(cached.iter().all(|s| s.signature.template.is_none()));
        let tool = Db::for_maintenance(&path).await.unwrap();
        let pair = |state: &str| vec![(blocked, state.to_owned()), (taught, state.to_owned())];
        assert_eq!(run(&tool, 8, BODY, false).await, pair("matched"));
        assert!(Arc::ptr_eq(&cached, &bot.teaching_samples(&scope).await.unwrap()));
        assert_eq!(run(&tool, 7, BODY, true).await, pair("updated"));
        let refreshed = bot.teaching_samples(&scope).await.unwrap();
        assert!(!Arc::ptr_eq(&cached, &refreshed));
        assert_eq!(refreshed.len(), 2);
        for (prior, after) in cached.iter().zip(refreshed.iter()) {
            assert_eq!(
                (prior.id, prior.mode, prior.command_id, prior.created_at, prior.score),
                (after.id, after.mode, after.command_id, after.created_at, after.score)
            );
            assert!(after.signature.has_active_template());
            assert_eq!(after.signature.identity(), identity);
            let mut without_template = after.signature.clone();
            without_template.template = None;
            assert_eq!(
                serde_json::to_value(without_template).unwrap(),
                serde_json::to_value(&old).unwrap()
            );
        }
        assert_eq!(run(&tool, 8, BODY, true).await, pair("already"));
        assert!(
            bot.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Blacklist, blocked, 9)
                .await
                .unwrap()
        );
        assert_eq!(run(&tool, 7, BODY, true).await, [(0, "missing".into())]);
        assert_eq!(run(&tool, 8, BODY, true).await, [(taught, "already".into())]);
        assert_eq!(bot.teaching_samples(&scope).await.unwrap().len(), 1);
        tool.close().await.unwrap();
        bot.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_command_cannot_authorize_another_pool_or_changed_metadata() {
        let db = Db::open(":memory:").await.unwrap();
        let old = legacy(&db, BODY).await;
        let [(blocked, _), (taught, _)] = db
            .teaching_change()
            .await
            .save_teaching_pair(&scope(), 7, 91, old, Some(0.99))
            .await
            .unwrap()
            .unwrap();
        let other = Scope {
            chats: vec![-100333, -100111],
            ..scope()
        };
        assert_eq!(
            db.backfill_teaching_templates(&other, vec![(7, plain(BODY))], true)
                .await
                .unwrap(),
            [(0, "missing".into())]
        );
        let changed = "招募兼職每天三百元 https://example.com/other";
        assert_eq!(
            run(&db, 7, changed, true).await,
            [(blocked, "mismatch".into()), (taught, "mismatch".into())]
        );
        db.call(move |conn| {
            conn.execute(
                "UPDATE teaching_samples SET signature=json_set(signature,'$.links',json('[]')) WHERE id=?",
                [blocked],
            )?;
            conn.execute(
                "UPDATE teaching_samples SET signature=json_set(signature,'$.template','other') WHERE id=?",
                [taught],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            run(&db, 7, BODY, true).await,
            [(blocked, "mismatch".into()), (taught, "mismatch".into())]
        );
        let rows = db.teaching_samples(&scope()).await.unwrap();
        assert_eq!(rows[0].signature.template.as_deref(), Some("other"));
        assert!(rows[1].signature.template.is_none());
    }

    #[tokio::test]
    async fn plain_text_is_archived_but_routes_and_automatic_sources_are_excluded() {
        let db = Db::open(":memory:").await.unwrap();
        assert_eq!(run(&db, 10, BODY, false).await, [(0, "missing".into())]);
        db.call(|conn| {
            assert_eq!(
                conn.query_row("SELECT count(*) FROM learner_feature_chat_keys", [], |row| row
                    .get::<_, i64>(0))?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
        let route = "https://example.org";
        let id = db
            .teaching_change()
            .await
            .save_teaching(&scope(), Mode::Blacklist, 10, 91, legacy(&db, route).await, None)
            .await
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(run(&db, 10, route, true).await, [(id, "ineligible".into())]);
        let text = "大家好";
        let id = db
            .teaching_change()
            .await
            .save_teaching(&scope(), Mode::Teach, 11, 92, legacy(&db, text).await, Some(1.0))
            .await
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(run(&db, 11, text, true).await, [(id, "updated".into())]);
        let job = db
            .begin_kick_teaching(&scope(), -100111, 42, 93)
            .await
            .unwrap()
            .unwrap();
        db.save_kick_teaching(&scope(), job, legacy(&db, BODY).await, 0.99, 94, None)
            .await
            .unwrap();
        assert_eq!(run(&db, 0, BODY, true).await, [(0, "ineligible".into())]);
        assert_eq!(run(&db, 12, BODY, true).await, [(0, "missing".into())]);
        let samples = db.teaching_samples(&scope()).await.unwrap();
        assert!(samples.iter().all(|s| !s.signature.has_active_template()));
        assert!(samples.iter().all(|s| s.signature.template.is_some() == (s.id == id)));
    }

    #[tokio::test]
    async fn a_write_error_rolls_back_the_entire_pair() {
        let db = Db::open(":memory:").await.unwrap();
        let old = legacy(&db, BODY).await;
        db.teaching_change()
            .await
            .save_teaching_pair(&scope(), 5, 91, old, Some(1.0))
            .await
            .unwrap();
        db.call(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER reject_second BEFORE UPDATE OF signature ON teaching_samples
             WHEN OLD.mode='teach' BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
            )
        })
        .await
        .unwrap();
        assert!(
            db.backfill_teaching_templates(&scope(), vec![(5, plain(BODY))], true)
                .await
                .is_err()
        );
        assert!(
            db.teaching_samples(&scope())
                .await
                .unwrap()
                .iter()
                .all(|s| s.signature.template.is_none())
        );
    }
}
