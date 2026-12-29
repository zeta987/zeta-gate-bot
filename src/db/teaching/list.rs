//! Present the two independently enforceable modes as one material per identity.

use std::collections::HashMap;

use super::{Connection, Db, DbError, OptionalExtension, Scope, Signature};
use crate::model::Authored;
use crate::teaching::Format;

#[derive(Debug, PartialEq)]
pub(crate) struct TeachingListItem {
    pub(crate) id: i64,
    pub(crate) blacklist_id: Option<i64>,
    pub(crate) teach_id: Option<i64>,
    pub(crate) blacklist_command: Option<i64>,
    pub(crate) teach_command: Option<i64>,
    pub(crate) format: Format,
    pub(crate) score: Option<f32>,
    pub(crate) sources: usize,
    pub(crate) variants: usize,
    pub(crate) variant_ids: Vec<i64>,
    pub(crate) duplicates: usize,
    pub(crate) has_original: bool,
}

impl TeachingListItem {
    pub(crate) const PAGE_SIZE: usize = 8;
}

// Stream originals on the SQLite worker. Only sample ids and match flags leave
// the worker, never an extra copy of the searchable corpus in the matcher cache.
fn original_matches(conn: &Connection, pool: &str, query: &str) -> rusqlite::Result<HashMap<i64, bool>> {
    let mut stmt = conn.prepare_cached(
        "SELECT s.id,o.body,o.urls FROM teaching_samples s
         JOIN teaching_manual_originals o ON o.sample_id=s.id WHERE s.scope=?1 AND s.command_id>0
         UNION ALL
         SELECT s.id,o.body,o.urls FROM teaching_samples s
         JOIN kick_teaching_sources k ON k.sample_id=s.id
         JOIN teaching_auto_originals o USING(sample_id,account) WHERE s.scope=?1 AND s.command_id=0",
    )?;
    let needle = query.to_lowercase();
    let mut matches = HashMap::new();
    let mut rows = stmt.query([pool])?;
    while let Some(row) = rows.next()? {
        let id = row.get::<_, i64>(0)?;
        if matches.get(&id) == Some(&true) {
            continue;
        }
        // Original::new omits empty material. Listing without a filter needs
        // only the existence of a retained original, not its contents.
        if needle.is_empty() || row.get::<_, String>(1)?.to_lowercase().contains(&needle) {
            matches.insert(id, true);
            continue;
        }
        let urls: Vec<String> =
            serde_json::from_str(&row.get::<_, String>(2)?).map_err(|_| rusqlite::Error::InvalidQuery)?;
        matches.insert(id, urls.iter().any(|url| url.to_lowercase().contains(&needle)));
    }
    Ok(matches)
}

impl Db {
    /// Cards keep the matching row for authorization, but operators withdraw by material ID.
    pub(crate) async fn teaching_material_id(&self, sample: i64) -> Result<Option<i64>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT max(other.id) FROM teaching_samples hit
                 JOIN teaching_samples other USING (scope,identity) WHERE hit.id=?",
                [sample],
                |row| row.get(0),
            )
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn teaching_list(
        &self,
        scope: &Scope,
        page: usize,
    ) -> Result<(usize, Vec<TeachingListItem>), DbError> {
        self.search_teaching(scope, Some(page), "").await
    }

    pub(crate) async fn search_teaching(
        &self,
        scope: &Scope,
        page: Option<usize>,
        query: &str,
    ) -> Result<(usize, Vec<TeachingListItem>), DbError> {
        // Keep the cached signatures and current provenance in the same generation.
        let guard = self.teaching_guard.read().await;
        let samples = self.teaching_samples(scope).await?;
        let pool = scope.key();
        let admin = scope.admin;
        let query = query.trim().to_owned();
        let (rows, originals, key, query) = self
            .call(move |conn| {
                let originals = original_matches(conn, &pool, &query)?;
                let key = if query.is_empty() {
                    None
                } else {
                    conn.query_row(
                        "SELECT secret FROM learner_feature_chat_keys WHERE chat_id=?",
                        [admin],
                        |row| row.get::<_, Vec<u8>>(0),
                    )
                    .optional()?
                };
                let rows = conn
                    .prepare_cached(
                        "SELECT max(s.id),max(CASE WHEN s.mode='blacklist' THEN s.id END),
                        max(CASE WHEN s.mode='teach' THEN s.id END),
                        max(CASE WHEN s.mode='teach' THEN s.score END),
                        count(DISTINCT k.account),coalesce(max(d.duplicates),0)
                 FROM teaching_samples s
                 LEFT JOIN kick_teaching_sources k ON k.sample_id=s.id
                 LEFT JOIN teaching_duplicates d ON d.scope=s.scope AND d.identity=s.identity
                 WHERE s.scope=? GROUP BY s.identity ORDER BY max(s.id) DESC",
                    )?
                    .query_map([pool], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, Option<i64>>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                            r.get::<_, Option<f32>>(3)?,
                            r.get::<_, u32>(4)? as usize,
                            r.get::<_, u32>(5)? as usize,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((rows, originals, key, query))
            })
            .await?;
        drop(guard);

        // Compare variants only for the requested results. Keep that CPU work
        // off both the SQLite worker and the current-thread runtime.
        let result = tokio::task::spawn_blocking(move || {
            let by_id: HashMap<_, _> = samples.iter().map(|s| (s.id, s)).collect();
            let all = query.is_empty();
            let signature = key.and_then(|key| {
                Signature::build(
                    &key,
                    &Authored {
                        text: query,
                        ..Default::default()
                    },
                    None,
                    None,
                )
            });
            // Either half can match. Keep the entire identity's source counts
            // and its variants across the pool, even for a narrow search.
            let selected: Vec<_> = rows
                .iter()
                .filter(|&&(_, blacklist, teach, ..)| {
                    all || [blacklist, teach].into_iter().flatten().any(|id| {
                        originals.get(&id) == Some(&true)
                            || signature
                                .as_ref()
                                .is_some_and(|q| by_id.get(&id).is_some_and(|s| s.signature.matches_query(q)))
                    })
                })
                .collect();
            let total = selected.len();
            let selected = match page {
                None => selected.as_slice(),
                Some(page) => page
                    .checked_sub(1)
                    .and_then(|index| selected.chunks(TeachingListItem::PAGE_SIZE).nth(index))
                    .unwrap_or_default(),
            };
            let original_command = |id: Option<i64>| {
                id.and_then(|id| by_id.get(&id))
                    .map(|s| s.command_id)
                    .filter(|&command| command > 0)
            };
            let mut items = Vec::with_capacity(selected.len());
            for &&(id, blacklist_id, teach_id, score, sources, duplicates) in selected {
                let signature = &by_id.get(&id).ok_or(rusqlite::Error::QueryReturnedNoRows)?.signature;
                let mut variant_ids = Vec::new();
                let mut variants = 0;
                for &(other, ..) in &rows {
                    if other != id && by_id.get(&other).is_some_and(|s| signature.variant_of(&s.signature)) {
                        variants += 1;
                        if variant_ids.len() < 3 {
                            variant_ids.push(other);
                        }
                    }
                }
                items.push(TeachingListItem {
                    id,
                    blacklist_id,
                    teach_id,
                    blacklist_command: original_command(blacklist_id),
                    teach_command: original_command(teach_id),
                    format: signature.format,
                    score,
                    sources,
                    variants,
                    variant_ids,
                    duplicates,
                    has_original: [blacklist_id, teach_id]
                        .into_iter()
                        .flatten()
                        .any(|id| originals.contains_key(&id)),
                });
            }
            Ok::<_, rusqlite::Error>((total, items))
        })
        .await??;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::teaching::{Mode, Submission};

    fn scope() -> Scope {
        Scope {
            admin: -100999,
            chats: vec![-100111, -100222],
        }
    }

    fn text(value: &str) -> Signature {
        Signature::build(
            b"test",
            &Authored {
                text: value.to_owned(),
                ..Authored::default()
            },
            None,
            None,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn search_uses_literal_text_and_hidden_urls_before_paging_distinct_materials() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let photo = crate::tg::media::MediaRef::from_message(&serde_json::json!({
            "photo": [{"file_id":"photo", "file_unique_id":"fixture", "file_size":100}]
        }))
        .unwrap();
        let mut ids = vec![];
        for command in 1..=10 {
            let mut authored = Authored {
                text: format!("課程 Example {command}"),
                ..Default::default()
            };
            if command == 1 {
                authored.has_media = true;
                authored.button_urls.push("https://example.org/Hidden?a=9%_x".into());
            } else if command == 10 {
                authored.text = "其他素材".into();
            }
            let sig = Signature::build(b"test", &authored, authored.has_media.then_some(&photo), None).unwrap();
            let [_, (id, _)] = db
                .teaching_change()
                .await
                .save_teaching_pair(&scope, command, 100, Submission::new(sig, &authored, false), None)
                .await
                .unwrap()
                .unwrap();
            ids.push(id);
        }
        for query in ["課", " eXampLe "] {
            let (total, rows) = db.search_teaching(&scope, None, query).await.unwrap();
            assert_eq!((total, rows.len(), rows[0].id, rows[8].id), (9, 9, ids[8], ids[0]));
            let (total, rows) = db.search_teaching(&scope, Some(1), query).await.unwrap();
            assert_eq!((total, rows.len(), rows[0].id), (9, 8, ids[8]));
            let (total, rows) = db.search_teaching(&scope, Some(2), query).await.unwrap();
            assert_eq!((total, rows.len(), rows[0].id), (9, 1, ids[0]));
            assert!(rows[0].has_original);
            assert_eq!(rows[0].format, Format::Image);
        }
        for query in ["hidden", "9%_", "%", "_", "1"] {
            let (total, rows) = db.search_teaching(&scope, Some(1), query).await.unwrap();
            assert_eq!((total, rows[0].id), (1, ids[0]), "{query}");
        }
        assert_eq!(db.search_teaching(&scope, Some(1), "課%程").await.unwrap().0, 0);
        assert_eq!(db.search_teaching(&scope, Some(1), "  ").await.unwrap().0, 10);
        let mut other = scope.clone();
        other.chats.push(-100333);
        assert_eq!(db.search_teaching(&other, Some(1), "課").await.unwrap(), (0, vec![]));
        assert_eq!(
            db.call(
                |conn| conn.query_row("SELECT count(*) FROM learner_feature_chat_keys", [], |r| r
                    .get::<_, i64>(0))
            )
            .await
            .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn search_finds_legacy_material_by_whole_text_or_either_destination_without_an_original() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let key = db.teaching_key(&scope, 100).await.unwrap();
        let body = "舊素材 @example_seller https://example.org/offer";
        let sig = Signature::build(
            &key,
            &Authored {
                text: body.into(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        let [_, (id, _)] = db
            .teaching_change()
            .await
            .save_teaching_pair(&scope, 1, 100, sig, None)
            .await
            .unwrap()
            .unwrap();
        for query in [body, "@example_seller", "https://example.org/offer"] {
            let (total, rows) = db.search_teaching(&scope, Some(1), query).await.unwrap();
            assert_eq!((total, rows[0].id, rows[0].has_original), (1, id, false));
        }
        assert_eq!(
            db.search_teaching(&scope, Some(1), "舊素材").await.unwrap(),
            (0, vec![])
        );
    }

    #[tokio::test]
    async fn duplicate_commands_count_once_only_when_they_change_neither_mode_nor_score() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let sig = Signature::fixture();
        let identity = sig.identity();
        let pair = async |command, score| {
            db.teaching_change()
                .await
                .save_teaching_pair(&scope, command, 100, sig.clone(), score)
                .await
        };
        let single = async |command| {
            db.teaching_change()
                .await
                .save_teaching(&scope, Mode::Blacklist, command, 100, sig.clone(), None)
                .await
                .unwrap()
        };
        let item = async || db.teaching_list(&scope, 1).await.unwrap().1.pop().unwrap();

        let (blacklist, _) = single(1).await.unwrap();
        assert_eq!(item().await.duplicates, 0);
        assert_eq!(single(2).await, Some((blacklist, false)));
        assert_eq!(single(2).await, Some((blacklist, false)));
        assert_eq!(item().await.duplicates, 1);
        let [_, (teach, _)] = pair(3, None).await.unwrap().unwrap();
        assert_eq!(item().await.duplicates, 1);
        assert_eq!(
            db.manual_teaching_state(&scope, &identity).await.unwrap(),
            (Some(blacklist), Some(teach), None)
        );
        pair(4, Some(0.8)).await.unwrap().unwrap();
        assert_eq!(item().await.duplicates, 1);
        assert_eq!(
            db.manual_teaching_state(&scope, &identity).await.unwrap(),
            (Some(blacklist), Some(teach), Some(0.8))
        );
        assert!(pair(5, Some(f32::NAN)).await.is_err());
        assert!(!db.seen_teaching_command(scope.admin, 5).await.unwrap());
        assert_eq!(item().await.duplicates, 1);
        pair(5, Some(1.0)).await.unwrap().unwrap();
        assert!(pair(5, Some(1.0)).await.unwrap().is_none());
        assert_eq!(
            item().await,
            TeachingListItem {
                id: teach,
                blacklist_id: Some(blacklist),
                teach_id: Some(teach),
                blacklist_command: Some(1),
                teach_command: Some(3),
                format: Format::Text,
                score: Some(0.8),
                duplicates: 2,
                has_original: false,
                sources: 0,
                variants: 0,
                variant_ids: vec![],
            }
        );
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Blacklist, blacklist, 101)
                .await
                .unwrap()
        );
        assert_eq!(item().await.duplicates, 2);
        assert!(
            db.teaching_change()
                .await
                .remove_teaching_pair(&scope, teach, 102)
                .await
                .unwrap()
        );
        assert!(pair(3, Some(1.0)).await.unwrap().is_none());
        assert_eq!(single(1).await, None);
        pair(6, None).await.unwrap().unwrap();
        assert_eq!(item().await.duplicates, 0);
    }

    #[tokio::test]
    async fn list_pages_count_direct_variants_once_and_pair_removal_checks_the_latest_id() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let mut other = scope.clone();
        other.chats.push(-100333);
        let first = text(
            "Example offer for conference tickets this afternoon with early registration and a discount code alpha @example_seller",
        );
        let last = text(
            "Example offer for conference tickets this afternoon with early registration and a discount code beta @example_seller",
        );
        assert!(first.variant_of(&last));
        let save = async |command, sig| {
            db.teaching_change()
                .await
                .save_teaching_pair(&scope, command, 100, sig, Some(1.0))
                .await
                .unwrap()
                .unwrap()
        };
        let [_, (old, _)] = save(1, first.clone()).await;
        for command in 2..=8 {
            save(command, text(&format!("Item {command}"))).await;
        }
        let [(blacklist, _), (new, _)] = save(9, last).await;
        let (count, rows) = db.teaching_list(&scope, 1).await.unwrap();
        assert_eq!((count, rows.len(), rows[0].id, rows[0].variants), (9, 8, new, 1));
        assert_eq!(rows[0].variant_ids, [old]);
        let (count, rows) = db.teaching_list(&scope, 2).await.unwrap();
        assert_eq!((count, rows.len(), rows[0].id, rows[0].variants), (9, 1, old, 1));
        assert_eq!(rows[0].variant_ids, [new]);
        for page in [0, 3, usize::MAX] {
            assert_eq!(db.teaching_list(&scope, page).await.unwrap(), (9, vec![]));
        }
        assert_eq!(db.teaching_list(&other, 1).await.unwrap(), (0, vec![]));
        assert_eq!(
            db.manual_teaching_state(&other, &first.identity()).await.unwrap(),
            (None, None, None)
        );
        assert!(
            !db.teaching_change()
                .await
                .remove_teaching_pair(&other, new, 101)
                .await
                .unwrap()
        );
        assert!(
            !db.teaching_change()
                .await
                .remove_teaching_pair(&scope, blacklist, 102)
                .await
                .unwrap()
        );
        assert!(
            db.teaching_change()
                .await
                .remove_teaching_pair(&scope, new, 103)
                .await
                .unwrap()
        );
        assert!(!db.teaching_active(&scope, new).await.unwrap());
        assert!(!db.teaching_active(&scope, blacklist).await.unwrap());
        assert!(db.teaching_active(&scope, old).await.unwrap());
        let (count, rows) = db.teaching_list(&scope, 1).await.unwrap();
        assert_eq!((count, rows[7].variants), (8, 0));
        assert!(
            !db.teaching_change()
                .await
                .remove_teaching_pair(&scope, new, 104)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn variant_previews_stop_at_three_and_exclude_different_routes() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let mut ids = vec![];
        for command in 1..=6 {
            let route = if command == 6 {
                "@example_other"
            } else {
                "@example_seller"
            };
            let sig = text(&format!(
                "Example offer for conference tickets this afternoon with early registration and a discount code {command} {route}",
            ));
            let [_, (id, _)] = db
                .teaching_change()
                .await
                .save_teaching_pair(&scope, command, 100, sig, None)
                .await
                .unwrap()
                .unwrap();
            ids.push(id);
        }
        let (total, rows) = db.teaching_list(&scope, 1).await.unwrap();
        assert_eq!(total, 6);
        assert_eq!(rows[0].variants, 0);
        assert!(rows[0].variant_ids.is_empty());
        assert_eq!(rows[5].variants, 4);
        assert_eq!(rows[5].variant_ids, [ids[4], ids[3], ids[2]]);
    }

    #[tokio::test]
    async fn last_source_release_resets_counts_and_pair_withdrawal_fences_pending_jobs() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let chat = scope.chats[0];
        let old = db.begin_kick_teaching(&scope, chat, 42, 100).await.unwrap().unwrap();
        let original = Authored {
            text: "Example offer".into(),
            ..Default::default()
        };
        assert!(
            db.save_kick_teaching(
                &scope,
                old,
                Submission::new(Signature::fixture(), &original, false),
                1.0,
                101,
                None
            )
            .await
            .unwrap()
        );
        for command in 1..=2 {
            db.teaching_change()
                .await
                .save_teaching(&scope, Mode::Blacklist, command, 102, Signature::fixture(), None)
                .await
                .unwrap()
                .unwrap();
        }
        let item = async || db.teaching_list(&scope, 1).await.unwrap().1.pop().unwrap();
        let blacklist = item().await.blacklist_id.unwrap();
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Blacklist, blacklist, 101)
                .await
                .unwrap()
        );
        assert_eq!(item().await.duplicates, 1);
        let (total, found) = db.search_teaching(&scope, Some(1), "offer").await.unwrap();
        assert_eq!((total, found[0].sources, found[0].duplicates), (1, 1, 1));
        assert!(found[0].has_original);
        let settings = crate::config::Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
        ])
        .unwrap();
        crate::status::revoke(&db, &settings, chat, 42, 103).await.unwrap();
        assert_eq!(db.teaching_list(&scope, 1).await.unwrap(), (0, vec![]));
        assert_eq!(db.search_teaching(&scope, Some(1), "offer").await.unwrap(), (0, vec![]));
        let pending = db.begin_kick_teaching(&scope, chat, 43, 104).await.unwrap().unwrap();
        db.teaching_change()
            .await
            .save_teaching_pair(&scope, 3, 105, Signature::fixture(), None)
            .await
            .unwrap()
            .unwrap();
        let fresh = item().await;
        assert_eq!(fresh.duplicates, 0);
        assert!(
            db.teaching_change()
                .await
                .remove_teaching_pair(&scope, fresh.id, 102)
                .await
                .unwrap()
        );
        assert!(
            !db.save_kick_teaching(&scope, pending, Signature::fixture(), 1.0, 106, None)
                .await
                .unwrap()
        );
        assert_eq!(db.teaching_list(&scope, 1).await.unwrap(), (0, vec![]));
    }

    #[tokio::test]
    async fn automatic_sources_are_distinct_across_modes_and_promotion_retains_prior_counts() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let sig = Signature::fixture();
        for &chat in &scope.chats {
            let job = db.begin_kick_teaching(&scope, chat, 42, 100).await.unwrap().unwrap();
            assert!(
                db.save_kick_teaching(&scope, job, sig.clone(), 1.0, 101, None)
                    .await
                    .unwrap()
            );
        }
        let item = async || db.teaching_list(&scope, 1).await.unwrap().1.pop().unwrap();
        assert_eq!(item().await.sources, 2);
        assert_eq!(item().await.blacklist_command, None);
        assert_eq!(item().await.teach_command, None);
        let auto = item().await;
        assert_eq!(
            db.manual_teaching_state(&scope, &sig.identity()).await.unwrap(),
            (auto.blacklist_id, auto.teach_id, None)
        );
        let promote = async |mode, command| {
            db.teaching_change()
                .await
                .save_teaching(&scope, mode, command, 102, sig.clone(), None)
                .await
                .unwrap()
                .unwrap()
                .0
        };
        let id = promote(Mode::Blacklist, 1).await;
        assert_eq!(item().await.blacklist_command, Some(1));
        assert_eq!(item().await.teach_command, None);
        assert_eq!(item().await.duplicates, 0);
        assert_eq!(item().await.sources, 2);
        assert_eq!(promote(Mode::Blacklist, 2).await, id);
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Blacklist, id, 101)
                .await
                .unwrap()
        );
        assert_eq!(item().await.duplicates, 1);
        promote(Mode::Teach, 3).await;
        assert_eq!(item().await.duplicates, 1);
        assert_eq!(item().await.sources, 0);
        assert_eq!(item().await.score, None);
    }
}
