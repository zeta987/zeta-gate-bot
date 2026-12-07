//! Per-chat moderation evidence, labels and lookup snapshots.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, types::Type};

use super::{
    Db, DbError,
    moderation::{CARRIER_ONLY_CASE, Case, PROFILE_POINTER_ONLY_CASE, Revision, retained_case_revision},
};
use crate::moderation::RevisionSnapshot;
use crate::spam::{
    self, Analysis, DestKind, Destination, Prepared, RegistryAsset as Asset, RegistrySnapshot, SharedHit, StoredFp,
    contact_key, url_host_key,
};

const DAY: i64 = 86_400;
const FINGERPRINT_LIMIT: i64 = 100;
const SHARED_FINGERPRINT_LIMIT: i64 = 20;
const MIN_FINGERPRINT_GRAMS: usize = 15;
const MIN_FINGERPRINT_DENSE: usize = 20;

/// The caller classifies the actor after checking Telegram moderation rights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrySignal {
    Member,
    AdminVote,
    AdminConfirmation,
    Automatic,
}

impl Db {
    /// Load relevant keys and fingerprints, including the current qualifying sender once.
    pub async fn registry_snapshot(
        &self,
        chat_id: i64,
        prepared: &Prepared,
        allowlist: HashSet<String>,
        now: i64,
        include_current: Option<i64>,
    ) -> Result<RegistrySnapshot, DbError> {
        self.pooled_registry_snapshot(chat_id, prepared, allowlist, now, include_current, &[])
            .await
    }

    pub(crate) async fn pooled_registry_snapshot(
        &self,
        chat_id: i64,
        prepared: &Prepared,
        allowlist: HashSet<String>,
        now: i64,
        include_current: Option<i64>,
        peers: &[i64],
    ) -> Result<RegistrySnapshot, DbError> {
        let has_destinations = !prepared.destinations.is_empty();
        let has_grams = prepared.allows_fingerprints()
            && prepared.dense_len >= MIN_FINGERPRINT_DENSE
            && prepared.grams.len() >= MIN_FINGERPRINT_GRAMS;
        let authored_grams = if prepared.carrier.is_none() {
            spam::authored_grams(prepared)
        } else {
            Vec::new()
        };
        if !has_destinations && !has_grams && authored_grams.is_empty() {
            return Ok(RegistrySnapshot {
                allowlist,
                ..RegistrySnapshot::default()
            });
        }
        let destination_values = json(&prepared.destinations.iter().map(|d| &d.value).collect::<Vec<_>>());
        let keys = json(
            &prepared
                .destinations
                .iter()
                .flat_map(destination_keys)
                .collect::<HashSet<_>>(),
        );
        let member_keys = member_keys(&prepared.destinations);
        let grams = gram_json(&prepared.grams);
        let body_grams = (!authored_grams.is_empty()).then(|| gram_json(&authored_grams));
        let peers = (!peers.is_empty()).then(|| json(&peers));
        let destinations_to_check = peers.as_ref().map(|_| prepared.destinations.clone());
        self.call(move |conn| {
            let peers = match peers {
                Some(peers) if shared_hits_available(conn)? => Some(peers),
                _ => None,
            };
            let mut snapshot = RegistrySnapshot { allowlist, ..RegistrySnapshot::default() };
            if has_destinations {
                (snapshot.member_handles, snapshot.member_contacts) = member_exemptions(conn, chat_id, &member_keys, now)?;
                let mut destinations = conn.prepare_cached(
                    "SELECT value, state FROM destinations WHERE chat_id=?1 AND value IN (SELECT value FROM json_each(?2))",
                )?;
                for row in destinations.query_map(params![chat_id, keys], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))? {
                    let (value, state) = row?;
                    match state.as_str() {
                        "confirmed" => { snapshot.confirmed_destinations.insert(value); }
                        "provisional" => { snapshot.provisional_destinations.insert(value); }
                        _ => {}
                    }
                }
                let mut campaigns = conn.prepare_cached(
                    "WITH wanted AS (SELECT DISTINCT value AS key FROM json_each(?2)),
                     accounts AS (
                        SELECT w.key, COALESCE(r.sender_chat_id,r.user_id) AS account
                          FROM revisions AS r CROSS JOIN json_each(r.destinations) AS d
                          JOIN wanted AS w ON w.key=json_extract(d.value,'$.value')
                          WHERE r.chat_id=?1 AND COALESCE(r.edit_date,r.date) BETWEEN ?3 AND ?4
                            AND r.non_tenured=1 AND r.lexicon>=4
                        UNION SELECT key, ?5 FROM wanted WHERE ?5 IS NOT NULL
                     )
                     SELECT key, COUNT(account) FROM accounts WHERE account IS NOT NULL GROUP BY key",
                )?;
                for row in campaigns.query_map(params![chat_id, destination_values, now.saturating_sub(DAY), now, include_current], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })? {
                    let (key, count) = row?;
                    snapshot.campaign_accounts.insert(key, u32::try_from(count).unwrap_or(u32::MAX));
                }
            }
            if has_grams {
                snapshot.fingerprints = fingerprints(conn, chat_id, &grams)?;
                if let Some(peers) = &peers {
                    load_shared_fingerprints(conn, &mut snapshot, peers, &grams)?;
                }
            }
            if let (Some(peers), Some(destinations)) = (&peers, destinations_to_check) {
                let keys = destinations.iter().filter(|d| !snapshot.exempts(d))
                    .flat_map(destination_keys)
                    .filter(|key| !snapshot.allowlist.contains(key) && !snapshot.confirmed_destinations.contains(key))
                    .collect::<HashSet<_>>();
                if !keys.is_empty() {
                    load_shared_destinations(conn, &mut snapshot, peers, &json(&keys))?;
                }
            }
            if let Some(grams) = body_grams
                && let Some((fp, source)) = best_body_fingerprint(conn, chat_id, &grams, peers.as_deref())?
            {
                snapshot.shared.body = (source != chat_id).then_some(SharedHit {
                    source_chat_id: source, kind: Asset::BodyFingerprint, ref_id: fp.id,
                });
                snapshot.confirmed_body_fingerprints.push(fp);
            }
            Ok(snapshot)
        }).await
    }

    /// Refresh each confirmed match once, even if multiple URLs share its host alias.
    pub async fn touch_registry_hits(
        &self,
        chat_id: i64,
        prepared: &Prepared,
        analysis: &Analysis,
        now: i64,
    ) -> Result<(), DbError> {
        self.touch_observation_hits(chat_id, prepared, analysis, now, &[]).await
    }

    pub(crate) async fn touch_observation_hits(
        &self,
        chat_id: i64,
        prepared: &Prepared,
        analysis: &Analysis,
        now: i64,
        shared_hits: &[SharedHit],
    ) -> Result<(), DbError> {
        let matched: HashSet<_> = analysis.dest_hits.iter().map(String::as_str).collect();
        let keys = prepared
            .destinations
            .iter()
            .filter(|d| matched.contains(d.value.as_str()))
            .flat_map(destination_keys)
            .collect::<HashSet<_>>();
        let body_fp = analysis.fp_confirmed_body;
        if keys.is_empty() && analysis.fp_hits.is_empty() && body_fp.is_none() && shared_hits.is_empty() {
            return Ok(());
        }
        let keys = json(&keys);
        let fps = json(&analysis.fp_hits);
        let shared_hits: HashSet<_> = shared_hits.iter().copied().collect();
        self.call(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE destinations SET hits=hits+1,last_hit_at=MAX(COALESCE(last_hit_at,created_at),?3)
                 WHERE chat_id=?1 AND state='confirmed' AND value IN (SELECT value FROM json_each(?2))",
                params![chat_id, keys, now],
            )?;
            tx.execute(
                "UPDATE fingerprints SET last_hit_at=MAX(COALESCE(last_hit_at,created_at),?3)
                 WHERE chat_id=?1 AND state='confirmed' AND id IN (SELECT value FROM json_each(?2))",
                params![chat_id, fps, now],
            )?;
            if let Some(id) = body_fp {
                tx.execute(
                    "UPDATE body_fingerprints SET last_hit_at=MAX(COALESCE(last_hit_at,created_at),?3)
                     WHERE chat_id=?1 AND id=?2 AND state='confirmed'",
                    params![chat_id, id, now],
                )?;
            }
            for hit in shared_hits {
                let count_hit = if hit.kind == Asset::Destination {
                    "hits=hits+1,"
                } else {
                    ""
                };
                tx.prepare_cached(&format!(
                    "UPDATE {} AS asset SET {count_hit}last_hit_at=MAX(COALESCE(last_hit_at,created_at),?3)
                     WHERE chat_id=?1 AND id=?2 AND state='confirmed' AND EXISTS (
                         SELECT 1 FROM labels l WHERE l.kind=?4 AND l.ref_id=asset.id AND l.chat_id=asset.chat_id
                           AND l.state='confirmed' AND l.admin_actor=1 AND l.retracted_at IS NULL
                     )",
                    hit.kind.table(),
                ))?
                .execute(params![hit.source_chat_id, hit.ref_id, now, hit.kind.kind()])?;
            }
            tx.commit()
        })
        .await
    }

    pub async fn learn_revision(
        &self,
        case_id: i64,
        revision: &Revision,
        actor_id: i64,
        signal: RegistrySignal,
        allowlist: &HashSet<String>,
        now: i64,
    ) -> Result<(), DbError> {
        let snapshot = revision.snapshot.clone();
        let revision_destinations = revision.destinations.clone();
        let chat_id = revision.chat_id;
        let message_id = revision.message_id;
        let destinations = revision
            .destinations
            .iter()
            .filter(|d| !allowlist.contains(&d.value))
            .cloned()
            .collect::<Vec<_>>();
        let member_keys = member_keys(&destinations);
        let label = Label {
            case_id,
            chat_id,
            actor_id: (actor_id != 0).then_some(actor_id),
            now,
            signal,
        };
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let belongs: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM cases WHERE id=?1 AND chat_id=?2 AND message_id=?3
                 AND NOT EXISTS (SELECT 1 FROM labels WHERE case_id=?1 AND retracted_at IS NOT NULL))",
                params![case_id, chat_id, message_id],
                |row| row.get(0),
            )?;
            if !belongs {
                return Ok(());
            }
            let snapshot: RevisionSnapshot = serde_json::from_str(&snapshot)
                .map_err(|err| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(err)))?;
            let body_variants = snapshot.body_variants(&revision_destinations);
            let (handles, contacts) = member_exemptions(&tx, chat_id, &member_keys, now)?;
            let mut keys = HashSet::new();
            for destination in destinations {
                if (destination.kind == DestKind::Handle && handles.contains(&destination.value))
                    || (destination.kind == DestKind::Contact && contacts.contains(&destination.value))
                {
                    continue;
                }
                if let Some(host) = url_host_key(&destination) {
                    keys.insert(("host", host));
                }
                keys.insert((kind(&destination), destination.value));
            }
            for (kind, value) in keys {
                label.learn_destination(&tx, kind, &value)?;
            }
            for mut grams in snapshot.variants {
                grams.sort_unstable();
                grams.dedup();
                if grams.len() < MIN_FINGERPRINT_GRAMS {
                    continue;
                }
                let id: i64 = tx.query_row(
                    "INSERT INTO fingerprints(chat_id,grams,dense_len,state,source,created_at)
                     VALUES(?1,?2,?3,'provisional','label',?4) ON CONFLICT(chat_id,grams)
                     DO UPDATE SET grams=excluded.grams RETURNING id",
                    params![chat_id, gram_blob(&grams), dense_lower_bound(&grams)?, now],
                    |row| row.get(0),
                )?;
                index_fingerprint(&tx, chat_id, id, &grams)?;
                label.learn(&tx, Asset::Fingerprint, id)?;
            }
            for grams in body_variants {
                let id = upsert_body_fingerprint(&tx, chat_id, &grams, now)?;
                label.learn(&tx, Asset::BodyFingerprint, id)?;
            }
            tx.commit()
        })
        .await
    }

    /// Learn a verified profile handle while the confirming moderator holds the case claim.
    pub(crate) async fn learn_profile_handle(
        &self,
        case: &Case,
        handle: &str,
        actor: i64,
        now: i64,
    ) -> Result<bool, DbError> {
        let Case {
            id: case_id,
            chat_id,
            message_id,
            revision,
            user_id,
            ..
        } = *case;
        let keys = json(&[handle]);
        let handle = handle.to_owned();
        let label = Label {
            case_id,
            chat_id,
            actor_id: Some(actor),
            now,
            signal: RegistrySignal::AdminConfirmation,
        };
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let claimed: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM cases c WHERE c.id=?1 AND c.chat_id=?2 AND c.message_id=?3
                 AND c.revision=?4 AND c.user_id=?5 AND c.state='processing' AND c.decided_by=?6
                 AND NOT EXISTS (SELECT 1 FROM labels WHERE case_id=c.id AND retracted_at IS NOT NULL)
                 AND NOT EXISTS (SELECT 1 FROM case_revisions WHERE case_id=c.id AND superseded=1)
                 AND NOT EXISTS (SELECT 1 FROM revisions r WHERE r.chat_id=c.chat_id AND r.message_id=c.message_id
                                 AND r.revision>c.revision))",
                params![case_id, chat_id, message_id, revision, user_id, actor],
                |row| row.get(0),
            )?;
            if !claimed || member_exemptions(&tx, chat_id, &keys, now)?.0.contains(&handle) {
                return Ok(false);
            }
            label.learn_destination(&tx, "handle", &handle)?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    pub async fn retract_case_labels(&self, case_id: i64, now: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            undo_registry_evidence(&tx, Some(case_id), None, now)?;
            retract_labels(&tx, case_id, now)?;
            tx.commit()
        })
        .await
    }

    pub(crate) async fn undo_user_registry_evidence(
        &self,
        chat_id: i64,
        user_id: i64,
        now: i64,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            undo_registry_evidence(&tx, None, Some((chat_id, user_id)), now)?;
            tx.commit()
        })
        .await
    }

    pub(crate) async fn retract_unban_labels(
        &self,
        chat_id: i64,
        user_id: i64,
        case_id: Option<i64>,
        now: i64,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            undo_registry_evidence(&tx, None, Some((chat_id, user_id)), now)?;
            if let Some(id) = case_id {
                retract_labels(&tx, id, now)?;
            }
            tx.commit()
        })
        .await
    }
}

fn retract_labels(conn: &Connection, case_id: i64, now: i64) -> rusqlite::Result<()> {
    let affected = conn
        .prepare_cached(
            "UPDATE labels SET retracted_at=?2 WHERE case_id=?1 AND retracted_at IS NULL RETURNING kind,ref_id",
        )?
        .query_map(params![case_id, now], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (kind, id) in affected {
        if let Some(asset) = Asset::from_kind(&kind) {
            asset.retract(conn, id)?;
        }
    }
    Ok(())
}

fn undo_registry_evidence(
    conn: &Connection,
    case_id: Option<i64>,
    user: Option<(i64, i64)>,
    now: i64,
) -> rusqlite::Result<()> {
    let (chat_id, user_id) = user.unzip();
    let mut hits = HashSet::new();
    let mut shared_body_cases = HashSet::new();
    {
        // The trigger handles local bans. The ban record also identifies shared body bans after case pruning.
        let mut statement = conn.prepare_cached(
            "UPDATE body_edit_bans SET undone_at=?4
             WHERE undone_at IS NULL AND (case_id=?1 OR (chat_id=?2 AND user_id=?3))
             RETURNING case_id,chat_id,fingerprint_id,
                 (SELECT f.chat_id FROM body_fingerprints f WHERE f.id=fingerprint_id AND f.chat_id<>body_edit_bans.chat_id)",
        )?;
        let mut rows = statement.query(params![case_id, chat_id, user_id, now])?;
        while let Some(row) = rows.next()? {
            if let Some(source_chat_id) = row.get::<_, Option<i64>>(3)? {
                shared_body_cases.insert(row.get::<_, i64>(0)?);
                hits.insert((
                    row.get::<_, i64>(1)?,
                    SharedHit {
                        source_chat_id,
                        kind: Asset::BodyFingerprint,
                        ref_id: row.get(2)?,
                    },
                ));
            }
        }
    }
    if shared_hits_available(conn)? {
        // Consume the recorded evidence so a repeated reversal cannot undo a later confirmation.
        let mut statement = conn.prepare_cached(
            "DELETE FROM shared_hits WHERE case_id IN (
                 SELECT id FROM cases WHERE id=?1 OR (chat_id=?2 AND user_id=?3)
             ) RETURNING (SELECT chat_id FROM cases WHERE id=shared_hits.case_id),source_chat_id,kind,ref_id,case_id",
        )?;
        let mut rows = statement.query(params![case_id, chat_id, user_id])?;
        while let Some(row) = rows.next()? {
            let kind: String = row.get(2)?;
            if let Some(asset) = Asset::from_kind(&kind) {
                if asset == Asset::BodyFingerprint {
                    shared_body_cases.insert(row.get(4)?);
                }
                hits.insert((
                    row.get::<_, i64>(0)?,
                    SharedHit {
                        source_chat_id: row.get(1)?,
                        kind: asset,
                        ref_id: row.get(3)?,
                    },
                ));
            }
        }
    }
    // Compute every family while the matched grams and the confirmed bridges still exist.
    for &(reading_chat, hit) in &hits {
        if hit.kind == Asset::BodyFingerprint {
            let mut suspend = conn.prepare_cached(&body_family_suspension("?1", "?2", "?3", "?4"))?;
            for chat in [hit.source_chat_id, reading_chat] {
                suspend.execute(params![hit.source_chat_id, hit.ref_id, chat, now])?;
            }
        }
    }
    for (
        _,
        SharedHit {
            source_chat_id: chat,
            kind: asset,
            ref_id: id,
        },
    ) in hits
    {
        conn.execute(
            "UPDATE labels SET retracted_at=?4
             WHERE kind=?1 AND ref_id=?2 AND chat_id=?3 AND retracted_at IS NULL",
            params![asset.kind(), id, chat, now],
        )?;
        // A pool reversal repudiates the asset itself, including older label support.
        conn.execute(
            &format!(
                "UPDATE {} SET retained_confirmation=0 WHERE chat_id=? AND id=? AND source='label'",
                asset.table()
            ),
            params![chat, id],
        )?;
        asset.retract(conn, id)?;
        if asset == Asset::BodyFingerprint {
            // Asset retraction may delete the source fingerprint and its suspension.
            conn.execute(
                "INSERT OR IGNORE INTO body_suspensions(chat_id,fingerprint_id,created_at) VALUES (?,?,?)",
                params![chat, id, now],
            )?;
        }
    }
    // Retract learning from the reversed shared ban even when /unban has no post-action case hook.
    for case_id in shared_body_cases {
        retract_labels(conn, case_id, now)?;
    }
    Ok(())
}

fn shared_hits_available(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name='shared_hits' AND type='table')",
        [],
        |row| row.get(0),
    )
}

pub(super) fn record_shared_hits(
    conn: &Connection,
    case_id: i64,
    now: i64,
    hits: &[SharedHit],
) -> rusqlite::Result<()> {
    if !hits.is_empty() {
        let mut insert = conn.prepare_cached(
            "INSERT INTO shared_hits(case_id,source_chat_id,kind,ref_id,created_at) VALUES (?,?,?,?,?)
             ON CONFLICT(case_id,kind,ref_id) DO NOTHING",
        )?;
        for hit in hits {
            insert.execute(params![case_id, hit.source_chat_id, hit.kind.kind(), hit.ref_id, now])?;
        }
    }
    Ok(())
}

fn json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("registry keys and gram integers serialize")
}

fn destination_keys(destination: &Destination) -> impl Iterator<Item = String> {
    std::iter::once(destination.value.clone()).chain(url_host_key(destination))
}

fn kind(destination: &Destination) -> &'static str {
    match destination.kind {
        DestKind::Handle => "handle",
        DestKind::Tme => "tme",
        DestKind::Url => "url",
        DestKind::Host => "host",
        DestKind::Contact => "contact",
    }
}

fn member_keys(destinations: &[Destination]) -> String {
    json(
        &destinations
            .iter()
            .filter_map(|d| match d.kind {
                DestKind::Handle => Some(serde_json::Value::from(d.value.as_str())),
                DestKind::Contact => d.value.strip_prefix("contact:")?.parse::<i64>().ok().map(Into::into),
                DestKind::Url | DestKind::Tme | DestKind::Host => None,
            })
            .collect::<Vec<_>>(),
    )
}

fn member_exemptions(
    conn: &Connection,
    chat_id: i64,
    keys: &str,
    now: i64,
) -> rusqlite::Result<(HashSet<String>, HashSet<String>)> {
    let mut handles = HashSet::new();
    let mut contacts = HashSet::new();
    if keys == "[]" {
        return Ok((handles, contacts));
    }
    let mut statement = conn.prepare_cached(&format!(
        "WITH wanted AS (
             SELECT u.user_id, u.username FROM json_each(?2) j JOIN usernames u ON u.username=j.value
             WHERE j.type='text'
             UNION ALL
             SELECT value, NULL FROM json_each(?2) WHERE type='integer'
         )
         SELECT w.username, m.user_id FROM wanted w
         JOIN members m ON m.user_id=w.user_id
         JOIN member_meta meta ON meta.chat_id=m.chat_id AND meta.user_id=m.user_id
         WHERE m.chat_id=?1 AND m.source IN ('join','seen')
           AND (w.username IS NULL OR w.username=lower(m.username))
           AND (meta.approved=1 OR (m.joined_at<=?3 AND meta.clean_msgs>=3))
           AND NOT EXISTS (
               SELECT 1 FROM cases c WHERE c.chat_id=m.chat_id AND c.user_id=m.user_id
                 AND c.state IN ('open','processing','muted','banned','learned_ban','confirmed')
                 AND NOT {CARRIER_ONLY_CASE} AND NOT {PROFILE_POINTER_ONLY_CASE}
           )",
    ))?;
    let mut rows = statement.query(params![chat_id, keys, now.saturating_sub(7 * DAY)])?;
    while let Some(row) = rows.next()? {
        if let Some(handle) = row.get::<_, Option<String>>(0)? {
            handles.insert(handle);
        } else {
            contacts.insert(contact_key(row.get(1)?));
        }
    }
    Ok((handles, contacts))
}

fn sqlite_gram(gram: u64) -> i64 {
    i64::from_le_bytes(gram.to_le_bytes())
}

fn gram_json(grams: &[u64]) -> String {
    json(&grams.iter().copied().map(sqlite_gram).collect::<Vec<_>>())
}

fn gram_blob(grams: &[u64]) -> Vec<u8> {
    grams.iter().flat_map(|gram| gram.to_le_bytes()).collect()
}

fn dense_lower_bound(grams: &[u64]) -> rusqlite::Result<i64> {
    // The engine guarantees eligibility and exposes only the grams of each variant.
    i64::try_from(MIN_FINGERPRINT_DENSE.max(grams.len().saturating_add(2)))
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))
}

fn index_fingerprint(conn: &Connection, chat_id: i64, id: i64, grams: &[u64]) -> rusqlite::Result<()> {
    let mut index = conn.prepare_cached("INSERT OR IGNORE INTO gram_index(chat_id,gram,fp_id) VALUES (?1,?2,?3)")?;
    for &gram in grams {
        index.execute(params![chat_id, sqlite_gram(gram), id])?;
    }
    Ok(())
}

fn stored_fingerprint(row: &Row<'_>) -> rusqlite::Result<StoredFp> {
    let blob: Vec<u8> = row.get(2)?;
    let (grams, _) = blob.as_chunks::<8>();
    Ok(StoredFp {
        id: row.get(0)?,
        confirmed: row.get::<_, String>(1)? == "confirmed",
        grams: grams.iter().copied().map(u64::from_le_bytes).collect(),
        dense_len: usize::try_from(row.get::<_, i64>(3)?)
            .map_err(|err| rusqlite::Error::FromSqlConversionFailure(3, Type::Integer, Box::new(err)))?,
    })
}

fn fingerprints(conn: &Connection, chat_id: i64, grams: &str) -> rusqlite::Result<Vec<StoredFp>> {
    let mut statement = conn.prepare_cached(
        "WITH incoming AS (SELECT DISTINCT value AS gram FROM json_each(?2)),
              candidates AS (
                SELECT gi.fp_id, COUNT(*) AS shared FROM incoming AS i
                JOIN gram_index AS gi ON gi.chat_id=?1 AND gi.gram=i.gram GROUP BY gi.fp_id
              )
         SELECT fp.id,fp.state,fp.grams,fp.dense_len FROM candidates c JOIN fingerprints fp ON fp.id=c.fp_id
         WHERE fp.chat_id=?1 AND fp.state IN ('confirmed','provisional')
           AND length(fp.grams) % 8=0 AND length(fp.grams)>=?3 AND fp.dense_len>=?4
         ORDER BY (fp.state='confirmed') DESC, 8.0 * c.shared / length(fp.grams) DESC, fp.id LIMIT ?5",
    )?;
    statement
        .query_map(
            params![
                chat_id,
                grams,
                (MIN_FINGERPRINT_GRAMS * 8) as i64,
                MIN_FINGERPRINT_DENSE as i64,
                FINGERPRINT_LIMIT
            ],
            stored_fingerprint,
        )?
        .collect()
}

fn load_shared_destinations(
    conn: &Connection,
    snapshot: &mut RegistrySnapshot,
    peers: &str,
    keys: &str,
) -> rusqlite::Result<()> {
    let mut statement = conn.prepare_cached(
        "SELECT d.value,d.chat_id,d.id FROM json_each(?1) AS peer
         CROSS JOIN destinations d ON d.chat_id=peer.value
         WHERE d.value IN (SELECT value FROM json_each(?2)) AND d.state='confirmed'
           AND EXISTS (SELECT 1 FROM labels l WHERE l.kind='destination' AND l.ref_id=d.id AND l.chat_id=d.chat_id
                       AND l.state='confirmed' AND l.admin_actor=1 AND l.retracted_at IS NULL)",
    )?;
    let mut rows = statement.query(params![peers, keys])?;
    while let Some(row) = rows.next()? {
        let value: String = row.get(0)?;
        snapshot.confirmed_destinations.insert(value.clone());
        snapshot.shared.destinations.entry(value).or_default().push(SharedHit {
            source_chat_id: row.get(1)?,
            kind: Asset::Destination,
            ref_id: row.get(2)?,
        });
    }
    Ok(())
}

fn load_shared_fingerprints(
    conn: &Connection,
    snapshot: &mut RegistrySnapshot,
    peers: &str,
    grams: &str,
) -> rusqlite::Result<()> {
    let mut statement = conn.prepare_cached(
        "WITH incoming AS (SELECT DISTINCT value AS gram FROM json_each(?2)),
              candidates AS (
                SELECT gi.fp_id,gi.chat_id,COUNT(*) AS shared FROM json_each(?1) AS peer
                CROSS JOIN incoming i
                CROSS JOIN gram_index gi ON gi.chat_id=peer.value AND gi.gram=i.gram GROUP BY gi.fp_id,gi.chat_id
              )
         SELECT fp.id,fp.state,fp.grams,fp.dense_len,fp.chat_id FROM candidates c JOIN fingerprints fp ON fp.id=c.fp_id
         WHERE fp.chat_id=c.chat_id AND fp.state='confirmed'
           AND length(fp.grams)%8=0 AND length(fp.grams)>=?3 AND fp.dense_len>=?4
           AND EXISTS (SELECT 1 FROM labels l WHERE l.kind='fingerprint' AND l.ref_id=fp.id AND l.chat_id=fp.chat_id
                       AND l.state='confirmed' AND l.admin_actor=1 AND l.retracted_at IS NULL)
         ORDER BY 8.0*c.shared/length(fp.grams) DESC,fp.id LIMIT ?5",
    )?;
    let mut rows = statement.query(params![
        peers,
        grams,
        (MIN_FINGERPRINT_GRAMS * 8) as i64,
        MIN_FINGERPRINT_DENSE as i64,
        SHARED_FINGERPRINT_LIMIT
    ])?;
    while let Some(row) = rows.next()? {
        let fp = stored_fingerprint(row)?;
        snapshot.shared.fingerprints.insert(
            fp.id,
            SharedHit {
                source_chat_id: row.get(4)?,
                kind: Asset::Fingerprint,
                ref_id: fp.id,
            },
        );
        snapshot.fingerprints.push(fp);
    }
    Ok(())
}

fn upsert_body_fingerprint(conn: &Connection, chat_id: i64, grams: &[u64], created_at: i64) -> rusqlite::Result<i64> {
    let id = conn
        .prepare_cached(
            "INSERT INTO body_fingerprints(chat_id,grams,dense_len,state,source,created_at)
             VALUES(?1,?2,?3,'provisional','label',?4) ON CONFLICT(chat_id,grams)
             DO UPDATE SET grams=excluded.grams RETURNING id",
        )?
        .query_row(
            params![chat_id, gram_blob(grams), dense_lower_bound(grams)?, created_at],
            |row| row.get(0),
        )?;
    let mut index =
        conn.prepare_cached("INSERT OR IGNORE INTO body_gram_index(chat_id,gram,fp_id) VALUES (?1,?2,?3)")?;
    for &gram in grams {
        index.execute(params![chat_id, sqlite_gram(gram), id])?;
    }
    Ok(id)
}

/// Shared by the local SQL trigger and the Rust transaction that reverses a pooled match.
pub(super) fn body_family_suspension(source: &str, fingerprint: &str, target: &str, now: &str) -> String {
    format!(
        "INSERT INTO body_suspensions(chat_id,fingerprint_id,created_at)
         SELECT {target},family.fp_id,{now}
         FROM (
             WITH first_hop(fp_id) AS MATERIALIZED (
                 SELECT {fingerprint} WHERE {source}={target}
                 UNION ALL
                 SELECT sibling.fp_id
                 FROM body_gram_index AS original
                 CROSS JOIN body_gram_index AS sibling ON sibling.chat_id={target} AND sibling.gram=original.gram
                 WHERE original.chat_id={source} AND original.fp_id={fingerprint} AND sibling.fp_id<>{fingerprint}
                 GROUP BY sibling.fp_id
                 HAVING COUNT(*)*5 >= 4*(SELECT COUNT(*) FROM body_gram_index
                                         WHERE chat_id={source} AND fp_id={fingerprint})
                     OR COUNT(*)*5 >= 4*(SELECT COUNT(*) FROM body_gram_index
                                         WHERE chat_id={target} AND fp_id=sibling.fp_id)
             )
             SELECT fp_id FROM first_hop
             UNION
             SELECT sibling.fp_id
             FROM first_hop
             CROSS JOIN body_gram_index AS member ON member.chat_id={target} AND member.fp_id=first_hop.fp_id
             CROSS JOIN body_gram_index AS sibling ON sibling.chat_id={target} AND sibling.gram=member.gram
             WHERE sibling.fp_id<>member.fp_id
               AND (first_hop.fp_id={fingerprint} OR EXISTS (
                   SELECT 1 FROM body_fingerprints fp WHERE fp.id=first_hop.fp_id AND fp.state='confirmed'
               ))
             GROUP BY member.fp_id,sibling.fp_id
             HAVING COUNT(*)*5 >= 4*(SELECT COUNT(*) FROM body_gram_index
                                     WHERE chat_id={target} AND fp_id=sibling.fp_id)
         ) AS family
         WHERE TRUE
         ON CONFLICT(chat_id,fingerprint_id) DO NOTHING"
    )
}

fn best_body_fingerprint(
    conn: &Connection,
    chat_id: i64,
    grams: &str,
    peers: Option<&str>,
) -> rusqlite::Result<Option<(StoredFp, i64)>> {
    // Rank before applying undo so the same body cannot fall through to an omitted-line variant.
    let mut statement = conn.prepare_cached(
        "WITH candidates AS (
           SELECT gi.fp_id, COUNT(*) AS shared FROM json_each(?2) AS i
           CROSS JOIN body_gram_index AS gi ON gi.chat_id=?1 AND gi.gram=i.value GROUP BY gi.fp_id
         ), best AS (
           SELECT fp.id,fp.state,fp.grams,fp.dense_len,fp.chat_id,8.0*c.shared/length(fp.grams) AS containment
           FROM candidates c JOIN body_fingerprints fp ON fp.id=c.fp_id
           WHERE fp.chat_id=?1 AND fp.state='confirmed'
             AND length(fp.grams) % 8=0 AND length(fp.grams)>=?3
           ORDER BY containment DESC, length(fp.grams) DESC, fp.id LIMIT 1
         )
         SELECT * FROM best WHERE ?4 OR NOT EXISTS (
           SELECT 1 FROM body_suspensions s WHERE s.chat_id=?1 AND s.fingerprint_id=best.id
         )",
    )?;
    let read = |row: &Row<'_>| Ok((stored_fingerprint(row)?, row.get::<_, i64>(4)?, row.get::<_, f64>(5)?));
    let min_bytes = (spam::MIN_BODY_GRAMS * 8) as i64;
    let local = statement
        .query_row(params![chat_id, grams, min_bytes, peers.is_some()], read)
        .optional()?;
    let Some(peers) = peers else {
        return Ok(local.map(|(fp, chat, _)| (fp, chat)));
    };
    let shared = conn.prepare_cached(
        "WITH candidates AS (
           SELECT gi.fp_id,gi.chat_id,COUNT(*) AS shared FROM json_each(?1) AS peer
           CROSS JOIN json_each(?2) AS i
           CROSS JOIN body_gram_index gi ON gi.chat_id=peer.value AND gi.gram=i.value GROUP BY gi.fp_id,gi.chat_id
         )
         SELECT fp.id,fp.state,fp.grams,fp.dense_len,fp.chat_id,8.0*c.shared/length(fp.grams) AS containment
         FROM candidates c JOIN body_fingerprints fp ON fp.id=c.fp_id
         WHERE fp.chat_id=c.chat_id AND fp.state='confirmed' AND length(fp.grams)%8=0 AND length(fp.grams)>=?3
           AND EXISTS (SELECT 1 FROM labels l WHERE l.kind='body_fingerprint' AND l.ref_id=fp.id AND l.chat_id=fp.chat_id
                       AND l.state='confirmed' AND l.admin_actor=1 AND l.retracted_at IS NULL)
           AND NOT EXISTS (SELECT 1 FROM body_suspensions s WHERE s.chat_id=fp.chat_id AND s.fingerprint_id=fp.id)
         ORDER BY containment DESC,length(fp.grams) DESC,fp.id LIMIT 1",
    )?.query_row(params![peers, grams, min_bytes], read).optional()?;
    let best = local
        .into_iter()
        .chain(shared)
        .max_by(|(left, left_chat, l), (right, right_chat, r)| {
            l.total_cmp(r)
                .then_with(|| left.grams.len().cmp(&right.grams.len()))
                .then_with(|| (*left_chat == chat_id).cmp(&(*right_chat == chat_id)))
                .then_with(|| right.id.cmp(&left.id))
        });
    if let Some((fp, source, _)) = best {
        let suspended = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM body_suspensions WHERE chat_id IN (?1,?2) AND fingerprint_id=?3)",
            params![chat_id, source, fp.id],
            |row| row.get::<_, bool>(0),
        )?;
        return Ok((!suspended).then_some((fp, source)));
    }
    Ok(None)
}

impl Asset {
    fn from_kind(kind: &str) -> Option<Self> {
        match kind {
            "destination" => Some(Self::Destination),
            "fingerprint" => Some(Self::Fingerprint),
            // After a rollback, the previous release still retracts and expires these labels, but skips recounting body rows.
            "body_fingerprint" => Some(Self::BodyFingerprint),
            _ => None,
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::Destination => "destination",
            Self::Fingerprint => "fingerprint",
            Self::BodyFingerprint => "body_fingerprint",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Destination => "destinations",
            Self::Fingerprint => "fingerprints",
            Self::BodyFingerprint => "body_fingerprints",
        }
    }

    fn support(self, conn: &Connection, id: i64) -> rusqlite::Result<(bool, i64, bool)> {
        conn.query_row(
            "SELECT COALESCE(MAX(admin_actor=1 AND state='confirmed'),0),
                    COUNT(DISTINCT CASE WHEN admin_actor=1 THEN actor_id END),COUNT(*)>0
             FROM labels WHERE kind=?1 AND ref_id=?2 AND retracted_at IS NULL AND state IN ('provisional','confirmed')",
            params![self.kind(), id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
    }

    fn retain_confirmations(self, conn: &Connection, expiry: Option<(i64, i64)>) -> rusqlite::Result<()> {
        let label_since = expiry.map(|(label_since, _)| label_since);
        let case_since = expiry.map(|(_, case_since)| case_since);
        // Keep evidence of the confirmation before its supporting labels are pruned.
        // An expired voter may have supplied an earlier quorum with a surviving voter.
        conn.execute(
            &format!(
                "WITH support AS (
                     SELECT l.ref_id, l.state, l.actor_id,
                            (?2 IS NOT NULL AND (l.created_at<?2 OR c.created_at<?3)) AS expires
                       FROM labels l JOIN cases c ON c.id=l.case_id
                      WHERE l.kind=?1 AND l.admin_actor=1 AND l.retracted_at IS NULL
                        AND l.state IN ('confirmed','provisional')
                 )
                 UPDATE {} AS asset SET retained_confirmation=1
                  WHERE asset.state='confirmed' AND asset.source='label' AND asset.retained_confirmation=0
                    AND (SELECT COUNT(*) FILTER (WHERE state='confirmed' AND expires)>0
                                OR COUNT(DISTINCT actor_id)>COUNT(DISTINCT actor_id) FILTER (WHERE NOT expires)
                                OR (COUNT(*) FILTER (WHERE state='confirmed' AND NOT expires)=0
                                    AND COUNT(DISTINCT actor_id) FILTER (WHERE NOT expires)<2)
                           FROM support WHERE ref_id=asset.id)",
                self.table()
            ),
            params![self.kind(), label_since, case_since],
        )?;
        Ok(())
    }

    fn retract(self, conn: &Connection, id: i64) -> rusqlite::Result<()> {
        let (explicit, actors, has_label) = self.support(conn, id)?;
        if !has_label {
            conn.execute(
                &format!(
                    "DELETE FROM {} WHERE id=? AND source='label' AND retained_confirmation=0",
                    self.table()
                ),
                [id],
            )?;
        } else if !explicit && actors < 2 {
            conn.execute(
                &format!(
                    "UPDATE {} SET state='provisional' WHERE id=? AND source='label' AND retained_confirmation=0",
                    self.table()
                ),
                [id],
            )?;
        }
        Ok(())
    }
}

struct Label {
    case_id: i64,
    chat_id: i64,
    actor_id: Option<i64>,
    now: i64,
    signal: RegistrySignal,
}

impl Label {
    fn learn_destination(&self, conn: &Connection, kind: &str, value: &str) -> rusqlite::Result<()> {
        let id = conn.query_row(
            "INSERT INTO destinations(chat_id,kind,value,state,source,created_at)
             VALUES(?1,?2,?3,'provisional','label',?4) ON CONFLICT(chat_id,kind,value)
             DO UPDATE SET value=excluded.value RETURNING id",
            params![self.chat_id, kind, value, self.now],
            |row| row.get(0),
        )?;
        self.learn(conn, Asset::Destination, id)
    }

    fn learn(&self, conn: &Connection, asset: Asset, id: i64) -> rusqlite::Result<()> {
        let confirmed = self.signal == RegistrySignal::AdminConfirmation;
        let admin_actor = matches!(
            self.signal,
            RegistrySignal::AdminVote | RegistrySignal::AdminConfirmation
        );
        let state = if confirmed { "confirmed" } else { "provisional" };
        let changed = conn.execute(
            "INSERT INTO labels(case_id,chat_id,kind,ref_id,state,created_at,actor_id,admin_actor)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(case_id,kind,ref_id) DO UPDATE SET
                 state=excluded.state,actor_id=excluded.actor_id,admin_actor=excluded.admin_actor
             WHERE labels.retracted_at IS NULL AND (
                 (excluded.state='confirmed' AND (labels.state='provisional' OR labels.admin_actor=0))
                 OR (labels.state='provisional' AND excluded.admin_actor=1 AND labels.admin_actor=0)
             )",
            params![
                self.case_id,
                self.chat_id,
                asset.kind(),
                id,
                state,
                self.now,
                self.actor_id,
                admin_actor
            ],
        )?;
        if changed != 0 {
            let (explicit, actors, _) = asset.support(conn, id)?;
            if explicit || actors >= 2 {
                conn.execute(
                    &format!(
                        "UPDATE {} SET state='confirmed',last_hit_at=MAX(COALESCE(last_hit_at,created_at),?2)
                     WHERE id=?1 AND (state<>'confirmed' OR ?3)",
                        asset.table()
                    ),
                    params![id, self.now, confirmed],
                )?;
            }
        }
        Ok(())
    }
}

pub(super) fn adopt_confirmation_provenance(conn: &Connection) -> rusqlite::Result<()> {
    for asset in [Asset::Destination, Asset::Fingerprint] {
        let table = asset.table();
        let has_provenance = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name='retained_confirmation')",
            [table],
            |row| row.get::<_, bool>(0),
        )?;
        if !has_provenance {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN retained_confirmation INTEGER NOT NULL DEFAULT 0"
            ))?;
            asset.retain_confirmations(conn, None)?;
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct BodyBackfill {
    pub inserted: usize,
    pub labels_copied: usize,
    pub skipped: usize,
}

pub(super) fn backfill_bodies(conn: &Connection) -> rusqlite::Result<BodyBackfill> {
    // Each case contributes its strongest legacy label to every body variant in its snapshot.
    // Copy in timestamp order so the first upsert gives each body its earliest copied label time.
    let cases = conn
        .prepare(
            "WITH ranked AS (
                SELECT l.id,l.case_id,l.chat_id,c.message_id,c.revision,l.created_at,
                       ROW_NUMBER() OVER (
                           PARTITION BY l.case_id
                           ORDER BY (l.state='confirmed') DESC, l.admin_actor DESC, l.created_at, l.id
                       ) AS rank
                FROM labels l
                JOIN fingerprints fp ON fp.id=l.ref_id AND fp.chat_id=l.chat_id
                JOIN cases c ON c.id=l.case_id AND c.chat_id=l.chat_id
                WHERE l.kind='fingerprint' AND l.retracted_at IS NULL AND l.state IN ('provisional','confirmed')
             )
             SELECT id,case_id,chat_id,message_id,revision,created_at
             FROM ranked WHERE rank=1 ORDER BY created_at,case_id",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut counts = BodyBackfill::default();
    let mut copy_label = conn.prepare_cached(
        "INSERT INTO labels(case_id,chat_id,kind,ref_id,state,actor_id,admin_actor,created_at)
         SELECT case_id,chat_id,'body_fingerprint',?2,state,actor_id,admin_actor,created_at FROM labels
         WHERE id=?1 AND kind='fingerprint'
         ON CONFLICT(case_id,kind,ref_id) DO NOTHING",
    )?;
    for (label_id, case_id, chat_id, message_id, revision, created_at) in cases {
        let retained = match retained_case_revision(conn, case_id, chat_id, message_id, revision) {
            Ok(retained) => retained,
            Err(
                rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::IntegralValueOutOfRange(..),
            ) => None,
            Err(error) => return Err(error),
        };
        let Some((rev, snapshot)) = retained.as_ref().and_then(|rev| {
            serde_json::from_str::<RevisionSnapshot>(&rev.snapshot)
                .ok()
                .map(|snapshot| (rev, snapshot))
        }) else {
            counts.skipped += 1;
            continue;
        };
        for grams in snapshot.body_variants(&rev.destinations) {
            let body_id = upsert_body_fingerprint(conn, chat_id, &grams, created_at)?;
            counts.labels_copied += copy_label.execute(params![label_id, body_id])?;
        }
    }

    let ids = conn
        .prepare("SELECT id FROM body_fingerprints")?
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    counts.inserted = ids.len();
    let mut confirm = conn.prepare_cached(
        "UPDATE body_fingerprints SET state='confirmed',
            last_hit_at=(SELECT MAX(created_at) FROM labels WHERE kind='body_fingerprint' AND ref_id=?1)
         WHERE id=?1",
    )?;
    for id in ids {
        let (explicit, actors, _) = Asset::BodyFingerprint.support(conn, id)?;
        if explicit || actors >= 2 {
            confirm.execute([id])?;
        }
    }
    Ok(counts)
}

/// Remove expired assets without changing the confidence of entries renewed on hits.
pub(super) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    let provisional_since = now.saturating_sub(7 * DAY);
    let confirmed_since = now.saturating_sub(30 * DAY);
    let case_since = now.saturating_sub(super::moderation::CASE_RETENTION);
    let expired =
        "(state='provisional' AND created_at<?1) OR (state='confirmed' AND COALESCE(last_hit_at,created_at)<?2)";
    for asset in [Asset::Destination, Asset::Fingerprint, Asset::BodyFingerprint] {
        conn.execute(
            &format!(
                "DELETE FROM labels WHERE kind=?3 AND ref_id IN (SELECT id FROM {} WHERE {expired})",
                asset.table()
            ),
            params![provisional_since, confirmed_since, asset.kind()],
        )?;
        conn.execute(
            &format!("DELETE FROM {} WHERE {expired}", asset.table()),
            [provisional_since, confirmed_since],
        )?;
        asset.retain_confirmations(conn, Some((confirmed_since, case_since)))?;
    }
    conn.execute("DELETE FROM labels WHERE created_at<?", [confirmed_since])?;
    if shared_hits_available(conn)? {
        conn.execute("DELETE FROM shared_hits WHERE created_at<?", [case_since])?;
    }
    Ok(())
}
