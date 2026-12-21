//! Offline inventory and optional restoration from operator-supplied owner messages.

use std::collections::BTreeMap;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use super::{Authored, Error, Original, Path, Scope, Value, invalid, json};
use crate::teaching::{self, Format, Signature};
use crate::tg::extract::utf16_slice;

struct Sample {
    id: i64,
    material: i64,
    command: i64,
    identity: String,
    signature: String,
    owner: bool,
    archived: bool,
}

impl Sample {
    fn matches(&self, candidate: &Signature) -> bool {
        if candidate.identity() != self.identity {
            return false;
        }
        // Compare every content field, including links and any existing template.
        // Old rows can predate templates. The bio opt-in is a separate owner decision.
        let Ok(Value::Object(mut fields)) = serde_json::from_str(&self.signature) else {
            return false;
        };
        fields.remove("plain_bio_review");
        let mut expected = candidate.clone();
        if !fields.contains_key("template") {
            expected.template = None;
        }
        Value::Object(fields) == json!(expected)
    }
}

// Telegram destinations can identify several spellings by the same digest.
fn external_url(text: &str) -> bool {
    let Ok(url) = url::Url::parse(text) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.');
    matches!(url.scheme(), "http" | "https")
        && text.contains("://")
        && !["t.me", "telegram.me", "telegram.dog"]
            .iter()
            .any(|&domain| host == domain || host.strip_suffix(domain).is_some_and(|prefix| prefix.ends_with('.')))
}

fn verify(group: &[Sample], key: &[u8], authored: &Authored) -> Option<teaching::Original> {
    let mut end = 0;
    for entity in &authored.entities {
        let label = utf16_slice(&authored.text, entity.offset, entity.length)?;
        if entity.offset < end || !label.contains('.') || label.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        end = entity.offset.checked_add(entity.length)?;
    }
    let candidate = Signature::build(key, authored, None, None)?;
    if !group.iter().all(|row| row.matches(&candidate)) {
        return None;
    }
    teaching::Original::new(authored, candidate.format, false)
}

fn restore(
    conn: &Connection,
    group: &[Sample],
    key: Option<&[u8]>,
    authored: Option<Authored>,
    apply: bool,
) -> rusqlite::Result<&'static str> {
    if group.iter().all(|s| s.archived) {
        return Ok("already");
    }
    let Some(key) = key else {
        return Ok("unsupported");
    };
    for sample in group {
        let Ok(stored) = serde_json::from_str::<Signature>(&sample.signature) else {
            return Ok("unsupported");
        };
        if sample.command <= 0 || !sample.owner || !matches!(stored.format, Format::Text | Format::Destination) {
            return Ok("unsupported");
        }
        if stored.format == Format::Destination && authored.as_ref().is_some_and(|a| !external_url(a.text.trim())) {
            return Ok("unsupported");
        }
    }
    let Some(authored) = authored else {
        return Ok("missing");
    };
    let Some(original) = verify(group, key, &authored) else {
        return Ok("mismatch");
    };
    if !apply {
        return Ok("verified");
    }
    for sample in group.iter().filter(|s| !s.archived) {
        let inserted = conn.execute(
            "INSERT INTO teaching_manual_originals(sample_id,kind,body,urls) VALUES(?,?,?,?)",
            params![
                sample.id,
                original.kind,
                original.body,
                json!(original.urls).to_string()
            ],
        )?;
        if inserted != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
    }
    Ok("updated")
}

pub(super) fn run(path: &Path, scope: &Scope, originals: Vec<Original>, apply: bool) -> Result<Value, Error> {
    let mut inputs = BTreeMap::new();
    for original in originals {
        let (command, authored) = original.into_sample()?;
        if command <= 0 || inputs.insert(command, authored).is_some() {
            return Err(invalid("expected distinct positive command IDs"));
        }
    }
    inventory(path, scope, inputs, apply)
        .map_err(|_| invalid("cannot inspect or restore teaching originals, check database access and schema"))
}

fn inventory(path: &Path, scope: &Scope, mut inputs: BTreeMap<i64, Authored>, apply: bool) -> rusqlite::Result<Value> {
    let mut conn = Connection::open_with_flags(
        path,
        if apply {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        },
    )?;
    let tx = if apply {
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.transaction_with_behavior(TransactionBehavior::Immediate)?
    } else {
        conn.pragma_update(None, "query_only", true)?;
        conn.transaction()?
    };
    let exists = |name: &str| {
        tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
            [name],
            |r| r.get::<_, bool>(0),
        )
    };
    let manual = exists("teaching_manual_originals")?;
    let automatic = exists("teaching_auto_originals")?;
    if apply && !(manual && automatic) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    if !exists("teaching_samples")? {
        if apply {
            return Err(rusqlite::Error::InvalidQuery);
        }
        return Ok(json!({"apply":false,"rows":[],"counts":{},"unmatched":inputs.into_keys().collect::<Vec<_>>()}));
    }
    let key = if exists("learner_feature_chat_keys")? {
        tx.query_row(
            "SELECT secret FROM learner_feature_chat_keys
             WHERE chat_id=? AND typeof(secret)='blob' AND length(secret)=32",
            [scope.admin],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .optional()?
    } else {
        None
    };
    // Only these fixed expressions vary with the schema. No input is interpolated.
    let manual = if manual {
        "EXISTS(SELECT 1 FROM teaching_manual_originals WHERE sample_id=s.id)"
    } else {
        "0"
    };
    let automatic = if automatic {
        "EXISTS(SELECT 1 FROM teaching_auto_originals JOIN kick_teaching_sources USING(sample_id,account)
                WHERE sample_id=s.id)"
    } else {
        "0"
    };
    let owner = if exists("teaching_commands")? {
        "EXISTS(SELECT 1 FROM teaching_commands WHERE admin=?2 AND command_id=s.command_id
                AND (sample_id IS NULL OR sample_id=s.id))"
    } else {
        "?2 IS NULL"
    };
    let sql = format!(
        "SELECT s.id,max(s.id) OVER (PARTITION BY s.identity) AS material,s.command_id,s.identity,s.signature,
                {owner}, CASE WHEN s.command_id>0 THEN {manual} ELSE {automatic} END
         FROM teaching_samples s WHERE s.scope=?1 ORDER BY material DESC,s.command_id,s.id"
    );
    let samples = tx
        .prepare(&sql)?
        .query_map(params![scope.key(), scope.admin], |r| {
            Ok(Sample {
                id: r.get(0)?,
                material: r.get(1)?,
                command: r.get(2)?,
                identity: r.get(3)?,
                signature: r.get(4)?,
                owner: r.get(5)?,
                archived: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut rows = Vec::new();
    let mut counts = BTreeMap::new();
    for group in samples.chunk_by(|a, b| a.material == b.material && a.command == b.command) {
        let first = &group[0];
        let command = (first.command > 0).then_some(first.command);
        let authored = inputs.remove(&first.command);
        let status = restore(&tx, group, key.as_deref(), authored, apply)?;
        *counts.entry(status).or_insert(0usize) += 1;
        rows.push(json!({"id":first.material,"command_id":command,"status":status}));
    }
    tx.commit()?;
    Ok(json!({"apply":apply,"rows":rows,"counts":counts,"unmatched":inputs.into_keys().collect::<Vec<_>>()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::model::TextEntity;

    const BODY: &str = "💡 example.org";

    fn scope() -> Scope {
        Scope {
            admin: -100999,
            chats: vec![-100222, -100111],
        }
    }

    fn original() -> Original {
        Original::WithUrls(7, BODY.into(), vec![(3, 11)])
    }

    async fn legacy(path: &Path, authored: Authored) -> i64 {
        let db = Db::open(path).await.unwrap();
        let key = db.teaching_key(&scope(), 90).await.unwrap();
        let mut sig = Signature::build(&key, &authored, None, None).unwrap();
        sig.template = None;
        let [_, (id, _)] = db
            .teaching_change()
            .await
            .save_teaching_pair(&scope(), 7, 91, sig, Some(0.98))
            .await
            .unwrap()
            .unwrap();
        db.close().await.unwrap();
        id
    }

    #[tokio::test]
    async fn preview_never_creates_or_upgrades_a_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.sqlite");
        assert!(run(&path, &scope(), vec![], false).is_err());
        assert!(!path.exists());
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE legacy(id INTEGER);")
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let report = run(&path, &scope(), vec![original()], false).unwrap();
        assert_eq!(report, json!({"apply":false,"rows":[],"counts":{},"unmatched":[7]}));
        assert!(run(&path, &scope(), vec![original()], true).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let path = dir.path().join("legacy.sqlite");
        let id = legacy(&path, original().into_sample().unwrap().1).await;
        Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE teaching_manual_originals; DROP TABLE teaching_auto_originals;")
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let report = run(&path, &scope(), vec![], false).unwrap();
        assert_eq!(report["rows"], json!([{"id":id,"command_id":7,"status":"missing"}]));
        let report = run(&path, &scope(), vec![original()], false).unwrap();
        assert_eq!(report["counts"], json!({"verified":1}));
        assert!(run(&path, &scope(), vec![original()], true).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn only_the_scoped_verified_pair_is_restored_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.sqlite");
        let id = legacy(&path, original().into_sample().unwrap().1).await;
        let other = Scope {
            chats: vec![-100333, -100111],
            ..scope()
        };
        let before = std::fs::read(&path).unwrap();
        let report = run(&path, &other, vec![original()], true).unwrap();
        assert_eq!(report["rows"], json!([]));
        assert_eq!(report["unmatched"], json!([7]));
        for wrong in [
            Original::Text(7, "💡 example.com".into()),
            Original::WithUrls(7, BODY.into(), vec![(1, 11)]),
            Original::WithUrls(7, BODY.into(), vec![(3, 11), (3, 11)]),
        ] {
            let report = run(&path, &scope(), vec![wrong], true).unwrap();
            assert_eq!(report["counts"], json!({"mismatch":1}));
        }
        assert!(run(&path, &scope(), vec![original(), original()], true).is_err());
        let report = run(&path, &scope(), vec![original()], false).unwrap();
        assert_eq!(
            report,
            json!({"apply":false,"rows":[{"id":id,"command_id":7,"status":"verified"}],
                   "counts":{"verified":1},"unmatched":[]})
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let check = |input| run(&path, &scope(), vec![input], true).unwrap()["counts"].clone();
        assert_eq!(check(original()), json!({"updated":1}));
        assert_eq!(check(Original::Text(7, "changed".into())), json!({"already":1}));
        let conn = Connection::open(&path).unwrap();
        let stored: i64 = conn
            .query_row(
                "SELECT count(*) FROM teaching_manual_originals JOIN teaching_samples s ON s.id=sample_id
                 WHERE body=? AND kind='text' AND urls=? AND command_id=7 AND created_at=91
                 AND (abs(score-0.98)<0.000001 OR mode='blacklist') AND json_extract(signature,'$.template') IS NULL",
                params![BODY, r#"["example.org"]"#],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, 2);
    }

    #[tokio::test]
    async fn only_full_external_destinations_can_be_restored() {
        for (text, status) in [
            ("https://example.org/item?a=1", "updated"),
            ("http://example.com/item", "updated"),
            ("example.org", "unsupported"),
            ("@example_seller", "unsupported"),
            ("https://t.me/example_seller", "unsupported"),
            ("https://example_seller.t.me", "unsupported"),
            ("https://telegram.me/+Example1234", "unsupported"),
            ("tg://resolve?domain=example_seller", "unsupported"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("fixture.sqlite");
            legacy(
                &path,
                Authored {
                    text: text.into(),
                    ..Default::default()
                },
            )
            .await;
            let report = run(&path, &scope(), vec![Original::Text(7, text.into())], true).unwrap();
            assert_eq!(report["rows"][0]["status"], status, "{text}");
        }
    }

    #[tokio::test]
    async fn hidden_targets_and_buttons_cannot_be_guessed_from_the_label() {
        for extra in [
            Authored {
                entities: vec![TextEntity {
                    kind: "text_link".into(),
                    offset: 3,
                    length: 11,
                    url: Some("https://example.com/hidden".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Authored {
                button_urls: vec!["https://example.com/button".into()],
                ..Default::default()
            },
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("fixture.sqlite");
            legacy(
                &path,
                Authored {
                    text: BODY.into(),
                    ..extra
                },
            )
            .await;
            let report = run(&path, &scope(), vec![original()], true).unwrap();
            assert_eq!(report["counts"], json!({"mismatch":1}));
        }
    }

    #[tokio::test]
    async fn failed_pair_write_rolls_back_and_missing_proof_is_never_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.sqlite");
        legacy(&path, original().into_sample().unwrap().1).await;
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_second BEFORE INSERT ON teaching_manual_originals
             WHEN EXISTS(SELECT 1 FROM teaching_manual_originals) BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .unwrap();
        assert!(run(&path, &scope(), vec![original()], true).is_err());
        let count = || {
            conn.query_row("SELECT count(*) FROM teaching_manual_originals", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(count(), 0);
        for sql in [
            "UPDATE teaching_commands SET admin=-100888",
            "UPDATE teaching_commands SET admin=-100999; UPDATE teaching_samples SET command_id=0",
            "UPDATE teaching_samples SET command_id=7; DELETE FROM learner_feature_chat_keys",
        ] {
            conn.execute_batch(sql).unwrap();
            let report = run(&path, &scope(), vec![original()], true).unwrap();
            assert_eq!(report["counts"], json!({"unsupported":1}));
            assert_eq!(count(), 0);
        }
        assert_eq!(
            conn.query_row("SELECT count(*) FROM learner_feature_chat_keys", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
