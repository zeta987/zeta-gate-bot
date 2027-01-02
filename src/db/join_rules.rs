//! Evidence snapshots and storage for join rules.

mod activity;
mod emoji;
mod enforcement;
mod lifecycle;
mod pending;
mod recovery;

pub(super) use emoji::eligible_emoji_ban;
pub(crate) use enforcement::RaidRuleBans;
pub(super) use enforcement::join_rule_exempt;
pub(crate) use lifecycle::ActivationResult;
pub(super) use lifecycle::settle_pass_join_rules;
pub(crate) use pending::PendingJoinRuleBan;
pub(super) use pending::remove_member_pending_bans;
pub(crate) use recovery::{JoinRuleBan, JoinRuleBanSource};

use std::collections::{BTreeMap, HashSet, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, types::Type};

use super::feature_rules::{PASS_EPISODE, POSITIVE, TRUSTED, VERIFICATION_EPISODES, passer_eligibility};
use super::{Db, DbError};
use crate::config::{ModerationMode, Settings};
use crate::feature_rules::Cohort;
use crate::join_rules::ChatActivity;
use crate::join_rules::{
    Diagnostics, Episode, JoinIdentity, JoinProfile, JoinRule, JoinTraits, Proposal, derive_traits,
};
use crate::learner_features::{DAY, enabled};

pub(crate) const MINING_INTERVAL: i64 = 3600;
const CONTROL_WINDOW: i64 = 30 * DAY;
pub(crate) const JOIN_PROFILE_MAX_AGE: i64 = 180;

const TABLES: &str = "
CREATE TABLE IF NOT EXISTS join_rules (
    id INTEGER PRIMARY KEY, traits TEXT NOT NULL UNIQUE, cutoff INTEGER NOT NULL, evidence_group TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('shadow','active','suspended','disabled')),
    created_at INTEGER NOT NULL, shadow_since INTEGER NOT NULL, state_changed_at INTEGER NOT NULL,
    proposal TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS join_rule_hits (
    rule_id INTEGER NOT NULL REFERENCES join_rules(id),
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
    action TEXT NOT NULL CHECK(action IN ('shadow','ban','holdout')),
    first_at INTEGER NOT NULL, last_at INTEGER NOT NULL,
    PRIMARY KEY(rule_id,chat_id,user_id,action)
);
CREATE INDEX IF NOT EXISTS join_rule_hits_member ON join_rule_hits(chat_id,user_id);
CREATE INDEX IF NOT EXISTS join_rule_bans_user ON join_rule_hits(user_id) WHERE action='ban';
CREATE INDEX IF NOT EXISTS learner_features_join_avatar ON learner_member_features(chat_id,join_avatar_hmac)
    WHERE join_avatar_hmac IS NOT NULL;
CREATE TABLE IF NOT EXISTS join_rule_activation_checks (
    rule_id INTEGER PRIMARY KEY REFERENCES join_rules(id),
    shadow_age INTEGER NOT NULL, hits INTEGER NOT NULL, removed INTEGER NOT NULL,
    controls INTEGER NOT NULL, matching_controls INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS join_rule_ban_notices (
    rule_id INTEGER NOT NULL REFERENCES join_rules(id), chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
    banned_at INTEGER NOT NULL, attempt INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL,
    PRIMARY KEY(rule_id,chat_id,user_id)
);
CREATE TABLE IF NOT EXISTS join_rule_raid_counts (
    raid_id INTEGER NOT NULL REFERENCES gate_raids(id) ON DELETE CASCADE,
    rule_id INTEGER NOT NULL REFERENCES join_rules(id),
    bans INTEGER NOT NULL,
    PRIMARY KEY(raid_id,rule_id)
);
CREATE TABLE IF NOT EXISTS join_rule_holdout_reviews (
    rule_id INTEGER NOT NULL REFERENCES join_rules(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL, chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
    passed_at INTEGER NOT NULL, active_since INTEGER NOT NULL,
    PRIMARY KEY(rule_id,session_id)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS join_rule_close_holdout_reviews AFTER UPDATE OF state ON join_rules
WHEN NEW.state<>'shadow' BEGIN
    DELETE FROM join_rule_holdout_reviews WHERE rule_id=NEW.id;
END;
";

pub(super) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(TABLES)?;
    conn.execute_batch(activity::SCHEMA)?;
    for column in ["required_baseline", "required_mature"] {
        if !super::migrate::has_column(conn, "join_rule_activation_checks", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE join_rule_activation_checks ADD COLUMN {column} INTEGER;"
            ))?;
        }
    }
    pending::migrate(conn)?;
    for column in ["name_kind", "join_name_kind"] {
        if !super::migrate::has_column(conn, "learner_member_features", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE learner_member_features ADD COLUMN {column} TEXT
                 CHECK({column} IN ('promo','words','caps','other'));"
            ))?;
        }
    }
    if !super::migrate::has_column(conn, "learner_member_features", "join_shared_avatar")? {
        conn.execute_batch(
            "ALTER TABLE learner_member_features ADD COLUMN join_shared_avatar INTEGER CHECK(join_shared_avatar IN (0,1));",
        )?;
    }
    if !super::migrate::has_column(conn, "learner_member_features", "join_control_profile")? {
        conn.execute_batch(
            "ALTER TABLE learner_member_features ADD COLUMN join_control_profile TEXT
             CHECK(join_control_profile IS NULL OR json_valid(join_control_profile));",
        )?;
    }
    if !super::migrate::has_column(conn, "learner_state", "join_rules_mined_at")? {
        conn.execute_batch(
            "ALTER TABLE learner_state ADD COLUMN join_rules_mined_at INTEGER;
             ALTER TABLE learner_state ADD COLUMN join_rules_fingerprint TEXT;
             ALTER TABLE learner_state ADD COLUMN join_rules_diagnostics TEXT;",
        )?;
    }
    if !super::migrate::has_column(conn, "learner_state", "join_rules_checked_at")? {
        conn.execute_batch("ALTER TABLE learner_state ADD COLUMN join_rules_checked_at INTEGER;")?;
    }
    if !super::migrate::has_column(conn, "learner_state", "join_rule_lifecycle_at")? {
        conn.execute_batch("ALTER TABLE learner_state ADD COLUMN join_rule_lifecycle_at INTEGER;")?;
    }
    if !super::migrate::has_column(conn, "join_rules", "suspension_reason")? {
        conn.execute_batch("ALTER TABLE join_rules ADD COLUMN suspension_reason TEXT;")?;
    }
    if !super::migrate::has_column(conn, "join_rules", "shadow_hourly_rate")? {
        conn.execute_batch("ALTER TABLE join_rules ADD COLUMN shadow_hourly_rate REAL;")?;
    }
    if !super::migrate::has_column(conn, "join_rules", "owner_reobserved")? {
        conn.execute_batch(
            "ALTER TABLE join_rules ADD COLUMN owner_reobserved INTEGER NOT NULL DEFAULT 0 CHECK(owner_reobserved IN (0,1));",
        )?;
    }
    if !super::migrate::has_column(conn, "join_rules", "holdout_active_since")? {
        conn.execute_batch("ALTER TABLE join_rules ADD COLUMN holdout_active_since INTEGER;")?;
    }
    if !super::migrate::has_column(conn, "sessions", "native_holdout_release")? {
        conn.execute_batch("ALTER TABLE sessions ADD COLUMN native_holdout_release TEXT;")?;
    }
    if !super::migrate::has_column(conn, "join_rule_activation_checks", "mature_passers")? {
        // The legacy total included trusted accounts. A fresh assessment must supply the new count.
        conn.execute_batch("ALTER TABLE join_rule_activation_checks ADD COLUMN mature_passers INTEGER;")?;
    }
    if !super::migrate::has_column(conn, "join_rule_activation_checks", "emoji_supported")? {
        conn.execute_batch("ALTER TABLE join_rule_activation_checks ADD COLUMN emoji_supported INTEGER;")?;
    }
    if !super::migrate::has_column(conn, "join_rule_hits", "holdout_sid")? {
        conn.execute_batch("ALTER TABLE join_rule_hits ADD COLUMN holdout_sid TEXT;")?;
    }
    if !super::migrate::has_column(conn, "join_rule_hits", "last_non_raid_ban_at")? {
        conn.execute_batch("ALTER TABLE join_rule_hits ADD COLUMN last_non_raid_ban_at INTEGER;")?;
        // Legacy rows retain only the first and latest bans. Recover the most recent known non-raid ban.
        conn.execute(
            "UPDATE join_rule_hits AS h SET last_non_raid_ban_at=(
                 SELECT max(known.at) FROM (SELECT h.first_at AS at UNION ALL SELECT h.last_at) AS known
                 WHERE known.at>unixepoch()-?1 AND NOT EXISTS (
                     SELECT 1 FROM gate_raids r WHERE r.chat_id=h.chat_id AND r.started_at<=known.at
                         AND (r.ended_at IS NULL OR r.ended_at>=known.at)
                 )
             ) WHERE h.action='ban' AND h.last_at>unixepoch()-?1",
            [MINING_INTERVAL],
        )?;
    }
    if !super::migrate::has_column(conn, "join_rule_hits", "last_raid_ban_at")? {
        conn.execute_batch("ALTER TABLE join_rule_hits ADD COLUMN last_raid_ban_at INTEGER;")?;
        enforcement::recover_legacy_raid_bans(conn)?;
    }
    if !super::migrate::has_column(conn, "join_rule_hits", "last_ban_raid_key")? {
        conn.execute_batch(
            "ALTER TABLE join_rule_hits ADD COLUMN last_ban_raid_key TEXT;
             UPDATE join_rule_hits AS h SET last_ban_raid_key=(
                 SELECT CASE WHEN count(*)=1 THEN min(r.id || ':' || r.started_at) END
                 FROM gate_raids r WHERE r.chat_id=h.chat_id AND r.started_at<=h.last_at
                    AND (r.ended_at IS NULL OR r.ended_at>=h.last_at)
             ) WHERE action='ban' AND last_at=last_raid_ban_at;",
        )?;
    }
    if !super::migrate::has_column(conn, "join_rule_hits", "gate_restore")? {
        conn.execute_batch("ALTER TABLE join_rule_hits ADD COLUMN gate_restore TEXT")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS join_rule_non_raid_bans ON join_rule_hits(rule_id,last_non_raid_ban_at,user_id)
         WHERE action='ban' AND last_non_raid_ban_at IS NOT NULL;
         CREATE INDEX IF NOT EXISTS join_rule_raid_bans ON join_rule_hits(rule_id,last_raid_ban_at,user_id)
         WHERE action='ban' AND last_raid_ban_at IS NOT NULL;",
    )?;
    recovery::migrate(conn)
}

pub(super) fn prune(conn: &mut Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM join_rule_hits AS h WHERE (last_at<?1 OR (last_at<?2 AND rule_id IN (
            SELECT id FROM join_rules WHERE state='disabled'
        ))) AND (h.action<>'ban' OR NOT EXISTS (
            SELECT 1 FROM bans b WHERE (b.chat_id,b.user_id)=(h.chat_id,h.user_id)
        ))",
        params![now.saturating_sub(90 * DAY), now.saturating_sub(30 * DAY)],
    )?;
    conn.execute(
        "DELETE FROM join_rule_ban_notices AS n WHERE NOT EXISTS (
            SELECT 1 FROM join_rule_hits h
            WHERE (h.rule_id,h.chat_id,h.user_id,h.action)=(n.rule_id,n.chat_id,n.user_id,'ban')
        )",
        [],
    )?;
    pending::prune(conn, now)?;
    recovery::prune(conn, now)
}

#[cfg(test)]
#[derive(Debug)]
pub(crate) struct ShadowRule {
    pub id: i64,
    pub rule: JoinRule,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LiveJoinRuleState {
    Shadow,
    Active,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LiveJoinRule {
    pub id: i64,
    pub rule: JoinRule,
    pub state: LiveJoinRuleState,
}

pub(crate) struct NewRule {
    pub id: i64,
    pub proposal: Proposal,
}

#[derive(Debug)]
pub(crate) struct ListedRule {
    pub id: i64,
    pub rule: JoinRule,
    pub state: String,
    pub shadow_accounts: i64,
    pub can_approve_early: bool,
    pub can_reobserve: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct NativeHoldoutRelease {
    pub at: i64,
    pub update_id: Option<i64>,
    pub human: bool,
}

pub(crate) struct Inputs {
    pub episodes: Vec<Episode>,
    pub activity: BTreeMap<i64, ChatActivity>,
    pub existing: HashSet<String>,
    pub stored: Vec<JoinRule>,
    pub fingerprint: u64,
}

pub(crate) struct MiningState {
    pub fingerprint: u64,
    pub diagnostics: Diagnostics,
}

#[derive(Default)]
pub(crate) struct JoinSnapshot {
    chat: i64,
    name_emoji: Option<[u8; 16]>,
    status_rule: Option<i64>,
    human: bool,
    emoji_only: bool,
    premium: Option<bool>,
    script: Option<String>,
    name_kind: Option<String>,
    styled: Option<bool>,
    username: Option<bool>,
    complete: bool,
    photo_bucket: Option<String>,
    bio: Option<u8>,
    channel: Option<u8>,
    bio_confirmed: Option<bool>,
    shared_avatar: Option<bool>,
}

impl JoinSnapshot {
    fn from_row(row: &Row<'_>, start: usize, chat: i64) -> rusqlite::Result<Self> {
        Ok(Self {
            chat,
            name_emoji: row.get_ref(start + 11)?.as_str().ok().and_then(emoji::name),
            status_rule: row.get_ref(start + 12)?.as_i64().ok().filter(|id| *id >= 0),
            human: false,
            emoji_only: false,
            premium: row.get(start)?,
            script: row.get(start + 1)?,
            styled: row.get(start + 2)?,
            username: row.get(start + 3)?,
            complete: row.get(start + 4)?,
            photo_bucket: row.get(start + 5)?,
            bio: row.get(start + 6)?,
            channel: row.get(start + 7)?,
            bio_confirmed: row.get(start + 8)?,
            shared_avatar: row.get(start + 9)?,
            name_kind: row.get(start + 10)?,
        })
    }

    pub(crate) fn traits(&self, user: i64, cutoff: i64) -> JoinTraits {
        let identity = JoinIdentity {
            premium: self.premium,
            script: self.script.as_deref(),
            name_kind: self.name_kind.as_deref(),
            styled: self.styled,
            username: self.username,
        };
        let profile = self.complete.then_some(JoinProfile {
            photo_bucket: self.photo_bucket.as_deref(),
            bio: self.bio,
            channel: self.channel,
            bio_confirmed: self.bio_confirmed,
            shared_avatar: self.shared_avatar,
        });
        let traits = derive_traits(identity, profile, user, cutoff).with_emoji(
            self.chat,
            self.name_emoji,
            self.status_rule,
            self.human,
        );
        if self.emoji_only { traits.emoji_only() } else { traits }
    }
}

fn timely_join_profile(alias: &str) -> String {
    format!(
        "{alias}.join_profile_fetched_at BETWEEN {alias}.direct_gate_at AND {alias}.direct_gate_at+{JOIN_PROFILE_MAX_AGE}"
    )
}

fn snapshot_fields() -> String {
    let legacy_identity = "f.join_is_premium IS NULL AND f.join_name_script IS NULL AND f.join_name_styled IS NULL
        AND f.join_has_username IS NULL AND f.identity_at<=f.joined_at+600";
    let fields = ["is_premium", "name_script", "name_styled", "has_username"]
        .map(|name| format!("coalesce(f.join_{name},CASE WHEN {legacy_identity} THEN f.{name} END)"))
        .join(",");
    format!("{fields},{}", frozen_profile_fields())
}

fn frozen_profile_fields() -> String {
    let usable_profile = format!("{} AND f.join_profile_fetched_at<=?2", timely_join_profile("f"));
    // Older joins never recorded the kind. A later identity refresh cannot supply it.
    format!(
        "coalesce({usable_profile},0),
            f.join_photo_bucket,f.join_bio_flags,f.join_pchat_flags,f.join_bio_has_confirmed_destination,
            f.join_shared_avatar,f.join_name_kind,f.join_name_emoji_hmac,f.join_status_rule"
    )
}

fn trusted_profile_fields(cutoff: &str) -> String {
    // Legacy rows still have aggregate profile flags. New lookups keep their own values, including NULLs.
    let observed = |name: &str, legacy: &str| {
        format!(
            "CASE WHEN f.join_control_profile IS NULL THEN {legacy}
             ELSE json_extract(f.join_control_profile,'$.{name}') END"
        )
    };
    let identity_at = observed("identity_at", "f.identity_at");
    let identity = ["is_premium", "name_script", "name_styled", "has_username"]
        .map(|name| {
            let field = observed(name, &format!("f.{name}"));
            format!("CASE WHEN {identity_at} BETWEEN {cutoff} AND f.profile_fetched_at THEN {field} END")
        })
        .join(",");
    let profile = [
        "photo_bucket",
        "bio_flags",
        "pchat_flags",
        "bio_has_confirmed_destination",
    ]
    .map(|name| observed(name, &format!("f.{name}")))
    .join(",");
    let shared_avatar = observed("shared_avatar", "CASE WHEN f.photo_bucket='0' THEN 0 END");
    format!(
        "{identity},1,{profile},{shared_avatar},
         CASE WHEN {identity_at} BETWEEN {cutoff} AND f.profile_fetched_at
              THEN json_extract(f.join_control_profile,'$.name_kind') END,
         CASE WHEN {identity_at} BETWEEN {cutoff} AND f.profile_fetched_at
              THEN json_extract(f.join_control_profile,'$.name_emoji_hmac') END,
         CASE WHEN json_type(f.join_control_profile,'$.status_rule')='integer'
              THEN json_extract(f.join_control_profile,'$.status_rule') END"
    )
}

struct EpisodeSnapshot {
    chat: i64,
    user: i64,
    at: i64,
    cohort: Cohort,
    veto_only_passer: bool,
    snapshot: JoinSnapshot,
}

impl EpisodeSnapshot {
    fn episode(&self, cutoff: i64) -> Episode {
        Episode {
            chat: self.chat,
            user: self.user,
            at: self.at,
            cohort: self.cohort,
            veto_only_passer: self.veto_only_passer,
            traits: self.snapshot.traits(self.user, cutoff),
        }
    }
}

pub(crate) fn join_evidence_ctes() -> String {
    format!(
        "{VERIFICATION_EPISODES}, join_evidence AS (
            SELECT f.chat_id,f.user_id,f.episode,f.outcome_at AS at,0 AS kind
            FROM learner_member_features f
            WHERE f.profile_sampled_at IS NULL AND {POSITIVE} AND f.outcome_at BETWEEN ?1 AND ?2
            UNION ALL SELECT chat_id,user_id,episode,at,1 FROM verification_episodes
            UNION ALL SELECT chat_id,user_id,episode,at,2 FROM unstarted_episodes
            UNION ALL SELECT chat_id,user_id,episode,at,3 FROM raid_episodes
        )"
    )
}

fn excluded_control_accounts(
    conn: &Connection,
    evidence: &str,
    since: i64,
    now: i64,
    chat: Option<i64>,
) -> rusqlite::Result<HashSet<(i64, i64)>> {
    conn.prepare_cached(&format!(
        "{evidence}
         SELECT f.chat_id,f.user_id FROM join_evidence e JOIN learner_member_features f USING(chat_id,user_id,episode)
         LEFT JOIN member_meta m USING(chat_id,user_id) LEFT JOIN members member USING(chat_id,user_id)
         WHERE (?3 IS NULL OR f.chat_id=?3) AND coalesce(f.is_admin,0)=0 AND f.expires_at>?2
           AND (e.kind=0 OR NOT ({TRUSTED}))
         UNION SELECT chat_id,user_id FROM learner_feature_removals WHERE at BETWEEN ?1 AND ?2
         UNION SELECT chat_id,user_id FROM learner_member_features
         WHERE leave_kind='kicked' AND left_at BETWEEN ?1 AND ?2
           AND (leave_detail='admin_ban' OR (leave_detail='bot_ban' AND outcome='admin_kick' AND outcome_at=left_at))"
    ))?
    .query_map(params![since, now, chat], |row| Ok((row.get(0)?, row.get(1)?)))?
    .collect()
}

fn episode_snapshots(
    conn: &Connection,
    settings: &Settings,
    since: i64,
    now: i64,
    activation_only: bool,
) -> rusqlite::Result<Vec<EpisodeSnapshot>> {
    scoped_snapshots(conn, settings, since, now, activation_only, None)
}

fn scoped_snapshots(
    conn: &Connection,
    settings: &Settings,
    since: i64,
    now: i64,
    activation_only: bool,
    only_chat: Option<i64>,
) -> rusqlite::Result<Vec<EpisodeSnapshot>> {
    // Both queries project four episode columns followed by the same join snapshot.
    const WIDTH: usize = 13;
    const AFTER_SNAPSHOT: usize = 4 + WIDTH;
    const AFTER_TRUSTED: usize = AFTER_SNAPSHOT + 1 + WIDTH;
    let control_since = now.saturating_sub(CONTROL_WINDOW);
    let evidence = join_evidence_ctes();
    // Restrict the input tables before the gate evidence is materialized. The
    // pooled miner keeps its original query and global account exclusions.
    let evidence = if only_chat.is_some() {
        format!(
            "WITH
            sessions AS NOT MATERIALIZED (SELECT * FROM main.sessions WHERE chat_id=?3),
            gate_strikes AS NOT MATERIALIZED (SELECT * FROM main.gate_strikes WHERE chat_id=?3),
            gate_raid_joiners AS NOT MATERIALIZED (SELECT * FROM main.gate_raid_joiners WHERE chat_id=?3),
            learner_member_features AS NOT MATERIALIZED (SELECT * FROM main.learner_member_features WHERE chat_id=?3),
            learner_feature_removals AS NOT MATERIALIZED (SELECT * FROM main.learner_feature_removals WHERE chat_id=?3),
            join_evidence AS ({evidence} SELECT * FROM join_evidence)"
        )
    } else {
        evidence
    };
    let excluded_controls = excluded_control_accounts(conn, &evidence, control_since, now, only_chat)?;
    let excluded_users: HashSet<i64> = excluded_controls.iter().map(|&(_, user)| user).collect();
    let fields = snapshot_fields();
    let trusted_fields = trusted_profile_fields("?6");
    let mut query = conn.prepare_cached(&format!(
        "{evidence}, cohort_episodes AS (
            SELECT f.chat_id,f.user_id,f.episode,
                coalesce(f.joined_at,f.requested_at,f.profile_sampled_at,f.first_post_at) AS at,4 AS kind
            FROM learner_member_features f LEFT JOIN member_meta m USING(chat_id,user_id)
            LEFT JOIN members member USING(chat_id,user_id)
            WHERE f.outcome='none' AND (f.profile_sampled_at BETWEEN ?6 AND ?2 OR (
                f.profile_sampled_at IS NULL AND ({TRUSTED}) AND (
                    f.joined_at BETWEEN ?6 AND ?2 OR coalesce(f.last_post_at,f.first_post_at) BETWEEN ?6 AND ?2
                    OR f.profile_fetched_at BETWEEN ?6 AND ?2
                )))
            UNION ALL
            SELECT f.chat_id,f.user_id,f.episode,f.first_post_at,5
            FROM learner_member_features f LEFT JOIN member_meta m USING(chat_id,user_id)
            LEFT JOIN members member USING(chat_id,user_id)
            WHERE f.profile_sampled_at IS NULL AND f.outcome='none' AND NOT ({TRUSTED})
                AND f.first_post_at BETWEEN ?1 AND ?2 AND f.verified AND f.flagged_at IS NULL AND f.actioned_at IS NULL
            UNION ALL SELECT * FROM join_evidence WHERE NOT ?4 OR kind=0
         )
         SELECT f.chat_id,f.user_id,c.at,c.kind,{fields},
            CASE WHEN c.kind=4 AND f.profile_fetched_at BETWEEN ?6 AND ?2 THEN f.profile_fetched_at END AS observed_at,
            {trusted_fields},
            CASE WHEN c.kind=0 AND f.user_id>0 AND f.user_id<>?5 AND f.is_admin=0 AND f.direct_gate_raid=0
              AND f.joined_at>?6 AND f.joined_at<=f.outcome_at AND coalesce(f.native_actor_is_bot,0)=0
              AND f.episode=(SELECT episode FROM learner_member_features
                  WHERE chat_id=f.chat_id AND user_id=f.user_id {latest})
              THEN coalesce(({removal}),0) ELSE 0 END,
            c.kind<4 AND EXISTS (SELECT 1 FROM join_rule_hits h WHERE h.user_id=f.user_id AND h.action='ban')
         FROM cohort_episodes c JOIN learner_member_features f USING(chat_id,user_id,episode)
         LEFT JOIN member_meta m USING(chat_id,user_id) LEFT JOIN members member USING(chat_id,user_id)
         LEFT JOIN bans b USING(chat_id,user_id)
         WHERE coalesce(f.is_admin,0)=0 AND f.expires_at>?2
           AND (c.kind NOT BETWEEN 1 AND 3 OR NOT ({TRUSTED}))
           AND (c.kind>=4 OR NOT EXISTS (
               SELECT 1 FROM join_rule_hits h WHERE (h.chat_id,h.user_id)=(f.chat_id,f.user_id) AND h.action='ban'
           ))
         ORDER BY f.chat_id,f.user_id,f.episode DESC",
        latest = super::learner_features::LATEST,
        removal = super::avatar_styles::removal_sql()
    ))?;
    let mut rows = query.query(params![
        since,
        now,
        only_chat,
        activation_only,
        super::name_pattern::GROUP_ANONYMOUS_BOT,
        control_since
    ])?;
    let mut episodes = Vec::new();
    let mut emoji_chats = HashSet::new();
    while let Some(row) = rows.next()? {
        let chat = row.get(0)?;
        let kind = row.get::<_, i64>(3)?;
        let user = row.get(1)?;
        if kind == 4 {
            if !enabled(settings, chat) || excluded_controls.contains(&(chat, user)) {
                continue;
            }
        } else if !settings.chat_allowed(chat) || settings.moderation_mode_for(chat) == ModerationMode::Off {
            continue;
        }
        let at = row.get(2)?;
        let cohort = match kind {
            0 => Cohort::Positive,
            1 => Cohort::VerificationRejected { at },
            2 => Cohort::UnstartedTimeout { at },
            3 => Cohort::RaidJoin { at },
            4 => Cohort::Trusted,
            _ => Cohort::Baseline,
        };
        // A ban or removal in another group disqualifies the user for ordinary
        // pooled rules only. Never hide a local counterexample from an emoji rule.
        let emoji_only = if kind == 4 {
            excluded_users.contains(&user)
        } else {
            row.get(AFTER_TRUSTED + 1)?
        };
        let mut snapshot = JoinSnapshot::from_row(row, 4, chat)?;
        snapshot.human = row.get(AFTER_TRUSTED)?;
        snapshot.emoji_only = emoji_only;
        if snapshot.human
            && (snapshot.name_emoji.is_some_and(|value| value != [0; 16])
                || snapshot.status_rule.is_some_and(|id| id > 0))
        {
            emoji_chats.insert(chat);
        }
        episodes.push(EpisodeSnapshot {
            chat,
            user,
            at,
            cohort,
            veto_only_passer: false,
            snapshot,
        });
        // A trusted member may have both a frozen join snapshot and a later profile observation.
        // Keep them separate so a rule never combines traits from the two observations.
        if let Some(at) = row.get(AFTER_SNAPSHOT)? {
            let mut snapshot = JoinSnapshot::from_row(row, AFTER_SNAPSHOT + 1, chat)?;
            snapshot.emoji_only = emoji_only;
            episodes.push(EpisodeSnapshot {
                chat,
                user,
                at,
                cohort,
                veto_only_passer: false,
                snapshot,
            });
        }
    }
    let pass_scope = if only_chat.is_some() {
        "s.chat_id=?3"
    } else {
        "?3 IS NULL"
    };
    let mut passers = conn.prepare_cached(&format!(
        "SELECT s.chat_id,s.user_id,coalesce(f.joined_at,s.created_at),s.decided_at,{fields},s.has_session_risk
         FROM learner_passer_sessions s
         LEFT JOIN learner_member_features f ON (f.chat_id,f.user_id)=(s.chat_id,s.user_id) AND f.episode={PASS_EPISODE}
             AND f.expires_at>?2
         WHERE {pass_scope} AND {} ORDER BY s.created_at DESC",
        passer_eligibility(if activation_only { 0 } else { DAY })
    ))?;
    let mut rows = passers.query(params![control_since, now, only_chat])?;
    while let Some(row) = rows.next()? {
        let chat = row.get(0)?;
        let user = row.get(1)?;
        if enabled(settings, chat) && !excluded_controls.contains(&(chat, user)) {
            let decided_at = row.get::<_, i64>(3)?;
            let mut snapshot = JoinSnapshot::from_row(row, 4, chat)?;
            snapshot.emoji_only = excluded_users.contains(&user);
            episodes.push(EpisodeSnapshot {
                chat,
                user,
                at: row.get(2)?,
                cohort: Cohort::Passer,
                veto_only_passer: row.get::<_, bool>(AFTER_SNAPSHOT)? || decided_at > now.saturating_sub(DAY),
                snapshot,
            });
        }
    }
    // With no observed human anchor the ordinary miner should see exactly its
    // original inputs, including the global account exclusions.
    episodes.retain(|s| {
        !s.snapshot.emoji_only
            || (emoji_chats.contains(&s.chat) && (s.snapshot.name_emoji.is_some() || s.snapshot.status_rule.is_some()))
    });
    emoji::append_control_profiles(conn, settings, since, now, only_chat, &mut episodes)?;
    Ok(episodes)
}

struct StoredRule<'a> {
    id: i64,
    rule: JoinRule,
    state: &'a str,
}

fn decode_rule<'a>(row: &'a Row<'_>) -> (Option<&'a str>, Option<StoredRule<'a>>) {
    let id = row.get::<_, i64>(0).ok().filter(|&id| id > 0);
    let key = row.get_ref(1).ok().and_then(|value| value.as_str().ok());
    let decoded = (|| {
        let cutoff = row.get::<_, i64>(2).ok().filter(|&cutoff| cutoff > 0)?;
        let state = row.get_ref(3).ok()?.as_str().ok()?;
        if !matches!(state, "shadow" | "active" | "suspended" | "disabled") {
            return None;
        }
        Some(StoredRule {
            id: id?,
            rule: JoinRule::parse(key?, cutoff)?,
            state,
        })
    })();
    if decoded.is_none() {
        tracing::warn!(rule_id = ?id, "skipping invalid stored join rule");
    }
    (key, decoded)
}

fn live_rules(conn: &Connection) -> rusqlite::Result<Arc<[LiveJoinRule]>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id,traits,cutoff,state FROM join_rules WHERE state IN ('shadow','active') ORDER BY id",
    )?;
    let mut rows = stmt.query([])?;
    let mut rules = Vec::new();
    while let Some(row) = rows.next()? {
        if let Some(StoredRule { id, rule, state }) = decode_rule(row).1 {
            let state = if state == "active" {
                LiveJoinRuleState::Active
            } else {
                LiveJoinRuleState::Shadow
            };
            rules.push(LiveJoinRule { id, rule, state });
        }
    }
    Ok(rules.into())
}

fn record_join_rule_shadows(
    conn: &Connection,
    rule_ids: Vec<i64>,
    chat: i64,
    user: i64,
    at: i64,
    selected_for_ban: bool,
) -> rusqlite::Result<()> {
    if rule_ids.is_empty() {
        return Ok(());
    }
    let mut insert = conn.prepare_cached(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at)
         SELECT id,?2,?3,'shadow',?4,?4 FROM join_rules WHERE id=?1
             AND (traits NOT GLOB 'emoji_v1:*' OR traits GLOB 'emoji_v1:' || ?2 || ':*') AND (?5 OR (
             state IN ('shadow','active') AND (shadow_since<?4 OR (shadow_since=?4 AND NOT owner_reobserved))
         )) ON CONFLICT(rule_id,chat_id,user_id,action) DO UPDATE SET first_at=CASE
             WHEN (SELECT (?5 AND excluded.first_at<shadow_since) OR (owner_reobserved AND excluded.first_at<=shadow_since)
                 FROM join_rules WHERE id=?1) THEN first_at
             WHEN (SELECT (owner_reobserved AND first_at<=shadow_since) OR (
                 NOT owner_reobserved AND shadow_since>created_at AND first_at<shadow_since
             ) FROM join_rules WHERE id=?1) THEN excluded.first_at
             ELSE min(first_at,excluded.first_at) END,last_at=max(last_at,excluded.last_at)",
    )?;
    for id in rule_ids {
        insert.execute(params![id, chat, user, at, selected_for_ban])?;
    }
    Ok(())
}

fn stored_rules(conn: &Connection) -> rusqlite::Result<(HashSet<String>, Vec<JoinRule>)> {
    let mut stmt = conn.prepare_cached("SELECT id,traits,cutoff,state FROM join_rules")?;
    let mut rows = stmt.query([])?;
    let mut keys = HashSet::new();
    let mut rules = Vec::new();
    while let Some(row) = rows.next()? {
        let (key, decoded) = decode_rule(row);
        // Even a malformed record can occupy its exact key in SQLite's unique index.
        if let Some(key) = key {
            keys.insert(key.to_owned());
        }
        if let Some(StoredRule { rule, .. }) = decoded {
            keys.insert(rule.key());
            rules.push(rule);
        }
    }
    Ok((keys, rules))
}

fn inputs_fingerprint(episodes: &[Episode], cutoff: i64, activity: &BTreeMap<i64, ChatActivity>) -> u64 {
    let mut episode_hashes = episodes
        .iter()
        .map(|episode| {
            let mut hasher = DefaultHasher::new();
            episode.hash(&mut hasher);
            hasher.finish()
        })
        .collect::<Vec<_>>();
    episode_hashes.sort_unstable();
    let mut hasher = DefaultHasher::new();
    "join-rule-inputs/v7".hash(&mut hasher);
    // Only the proposal floor affects mining. Elapsed hours and the mature
    // threshold are checked by the lifecycle, not by the candidate selector.
    for (chat, population) in activity {
        chat.hash(&mut hasher);
        population.target.baseline.hash(&mut hasher);
    }
    cutoff.hash(&mut hasher);
    episode_hashes.hash(&mut hasher);
    hasher.finish()
}

pub(crate) fn read_join_rule_inputs(
    conn: &Connection,
    settings: &Settings,
    since: i64,
    now: i64,
) -> rusqlite::Result<Inputs> {
    let cutoff = settings.learner_new_account_id_cutoff;
    let episodes: Vec<Episode> = episode_snapshots(conn, settings, since, now, false)?
        .iter()
        .map(|episode| episode.episode(cutoff))
        .collect();
    let activity = activity::load(conn, settings, now, None)?;
    let fingerprint = inputs_fingerprint(&episodes, cutoff, &activity);
    let (existing, stored) = stored_rules(conn)?;
    Ok(Inputs {
        episodes,
        activity,
        existing,
        stored,
        fingerprint,
    })
}

impl Db {
    pub(crate) async fn claim_join_rule_check(&self, now: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            let cutoff = now.saturating_sub(MINING_INTERVAL);
            Ok(conn.execute(
                "UPDATE learner_state SET join_rules_checked_at=?1 WHERE id=1
                   AND max(coalesce(join_rules_checked_at,?2),coalesce(join_rules_mined_at,?2))<=?2",
                params![now, cutoff],
            )? != 0)
        })
        .await
    }

    pub(crate) async fn join_rule_inputs(
        &self,
        settings: Arc<Settings>,
        since: i64,
        now: i64,
    ) -> Result<Inputs, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let inputs = read_join_rule_inputs(&tx, &settings, since, now)?;
            tx.commit()?;
            Ok(inputs)
        })
        .await
    }

    pub(crate) async fn join_rule_mining_state(&self) -> Result<Option<MiningState>, DbError> {
        self.call(|conn| {
            conn.query_row(
                "SELECT join_rules_fingerprint,join_rules_diagnostics FROM learner_state
                 WHERE id=1 AND join_rules_mined_at IS NOT NULL",
                [],
                |row| {
                    Ok(MiningState {
                        fingerprint: row.get::<_, String>(0)?.parse().map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error))
                        })?,
                        diagnostics: serde_json::from_str(&row.get::<_, String>(1)?).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error))
                        })?,
                    })
                },
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn finish_join_rule_mining(
        &self,
        proposals: Vec<Proposal>,
        now: i64,
        fingerprint: u64,
        diagnostics: Diagnostics,
    ) -> Result<Vec<NewRule>, DbError> {
        self.change_join_rules(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let fingerprint = fingerprint.to_string();
            let diagnostics = serde_json::to_string(&diagnostics)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            let changed = tx.execute(
                "UPDATE learner_state SET join_rules_mined_at=?1,join_rules_fingerprint=?2,join_rules_diagnostics=?3
                 WHERE id=1 AND (join_rules_mined_at IS NULL OR
                     join_rules_mined_at<=?4 AND join_rules_fingerprint<>?2)",
                params![now, fingerprint, diagnostics, now.saturating_sub(MINING_INTERVAL)],
            )?;
            let mut created = Vec::new();
            if changed != 0 && !proposals.is_empty() {
                let (keys, mut stored) = stored_rules(&tx)?;
                let mut insert = tx.prepare_cached(
                    "INSERT INTO join_rules(traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
                     VALUES(?1,?2,?3,'shadow',?4,?4,?4,?5) ON CONFLICT(traits) DO NOTHING RETURNING id",
                )?;
                for proposal in proposals {
                    let key = proposal.rule.key();
                    if keys.contains(&key) || stored.iter().any(|rule| proposal.rule.overlaps(*rule)) {
                        continue;
                    }
                    let counts = serde_json::to_string(&proposal.counts)
                        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
                    let id = insert.query_row(
                        params![key, proposal.rule.cutoff, proposal.group.key(), now, counts],
                        |row| row.get(0),
                    ).optional()?;
                    if let Some(id) = id {
                        stored.push(proposal.rule);
                        created.push(NewRule { id, proposal });
                    }
                }
            }
            tx.commit()?;
            Ok(created)
        }).await
    }

    pub(crate) async fn live_join_rules(&self) -> Result<Arc<[LiveJoinRule]>, DbError> {
        let mut cache = self.join_rule_matcher.lock().await;
        if let Some(loaded) = cache.as_ref() {
            return Ok(loaded.clone());
        }
        let rules = self.call(|conn| live_rules(conn)).await?;
        *cache = Some(rules.clone());
        Ok(rules)
    }

    #[cfg(test)]
    pub(crate) async fn shadow_join_rules(&self) -> Result<Arc<[ShadowRule]>, DbError> {
        Ok(self
            .live_join_rules()
            .await?
            .iter()
            .filter_map(|rule| {
                (rule.state == LiveJoinRuleState::Shadow).then_some(ShadowRule {
                    id: rule.id,
                    rule: rule.rule,
                })
            })
            .collect())
    }

    pub(crate) async fn join_rule_profile(
        &self,
        chat: i64,
        user: i64,
        episode: i64,
        at: i64,
    ) -> Result<Option<(JoinSnapshot, i64)>, DbError> {
        self.call(move |conn| {
            let fields = snapshot_fields();
            conn.prepare_cached(&format!(
                "SELECT f.direct_gate_at,{fields} FROM learner_member_features f WHERE f.chat_id=?1 AND f.user_id=?3 AND f.episode=?4
                   AND f.direct_gate_at IS NOT NULL AND (f.join_profile_fetched_at<=?2 OR (
                       f.join_profile_fetched_at IS NULL AND f.join_status_rule>0
                       AND ?2 BETWEEN f.direct_gate_at AND f.direct_gate_at+{JOIN_PROFILE_MAX_AGE}))
                   AND NOT coalesce(f.is_admin,0) AND f.expires_at>?2
                   AND f.episode=(SELECT episode FROM learner_member_features WHERE chat_id=?1 AND user_id=?3 {latest})",
                latest = super::learner_features::LATEST,
            ))?
            .query_row(params![chat, at, user, episode], |row| {
                Ok((JoinSnapshot::from_row(row, 1, chat)?, row.get(0)?))
            })
            .optional()
        }).await
    }

    pub(crate) async fn record_join_rule_hits(
        &self,
        rule_ids: Vec<i64>,
        chat: i64,
        user: i64,
        at: i64,
    ) -> Result<(), DbError> {
        if rule_ids.is_empty() {
            return Ok(());
        }
        self.call(move |conn| {
            let tx = conn.transaction()?;
            if enforcement::join_rule_exempt(&tx, chat, user, at)? {
                return Ok(());
            }
            record_join_rule_shadows(&tx, rule_ids, chat, user, at, false)?;
            tx.commit()
        })
        .await
    }

    pub(crate) async fn shadow_join_rule_count(&self) -> Result<i64, DbError> {
        Ok(self
            .live_join_rules()
            .await?
            .iter()
            .filter(|rule| rule.state == LiveJoinRuleState::Shadow)
            .count() as i64)
    }

    pub(super) async fn join_rule_count(&self) -> Result<i64, DbError> {
        self.call(|conn| {
            let mut stmt = conn.prepare_cached("SELECT id,traits,cutoff,state FROM join_rules")?;
            let mut rows = stmt.query([])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                count += i64::from(decode_rule(row).1.is_some());
            }
            Ok(count)
        })
        .await
    }

    pub(crate) async fn join_rule_page(&self, offset: i64, limit: i64) -> Result<Vec<ListedRule>, DbError> {
        self.call(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id,traits,cutoff,state,(
                    SELECT count(DISTINCT user_id) FROM join_rule_hits h WHERE h.rule_id=join_rules.id AND h.action='shadow'
                      AND (traits NOT GLOB 'emoji_v1:*' OR traits GLOB 'emoji_v1:' || h.chat_id || ':*')
                      AND (h.first_at>shadow_since OR (h.first_at=shadow_since AND NOT owner_reobserved))
                 ), state='shadow' AND shadow_since=created_at AND NOT owner_reobserved AND NOT EXISTS (
                    SELECT 1 FROM join_rule_holdout_reviews q WHERE q.rule_id=join_rules.id
                 ), state='suspended' OR EXISTS (
                    SELECT 1 FROM join_rule_holdout_reviews q WHERE q.rule_id=join_rules.id
                 ) FROM join_rules ORDER BY id DESC",
            )?;
            let mut rows = stmt.query([])?;
            let mut page = Vec::new();
            let mut remaining = offset;
            while (page.len() as i64) < limit && let Some(row) = rows.next()? {
                let Some(StoredRule { id, rule, state }) = decode_rule(row).1 else { continue };
                if remaining > 0 {
                    remaining -= 1;
                    continue;
                }
                let can_reobserve = row.get::<_, bool>(6)?;
                // An active rule can still receive sibling hits. During a holdout review
                // the same promotion assessment determines whether the rule can resume.
                let shadow_accounts = if rule.emoji.is_some()
                    && (state == "active" || (state == "shadow" && can_reobserve))
                {
                    lifecycle::promotion_observation(conn, id)?.map_or(0, |(_, hits)| hits)
                } else {
                    row.get(4)?
                };
                page.push(ListedRule {
                    id,
                    rule,
                    state: state.to_owned(),
                    shadow_accounts,
                    can_approve_early: rule.emoji.is_none() && row.get(5)?,
                    can_reobserve,
                });
            }
            Ok(page)
        }).await
    }
}

#[cfg(test)]
mod tests;
