//! Rebuild one group's review feedback from current, attributable decisions.

use rusqlite::{Row, params};

use super::avatar_styles::{feedback_cases, release_sql, removal_protections, removal_sql};
use super::control_profiles::eligible_sql;
use super::join_rules::JOIN_PROFILE_MAX_AGE;
use super::learner_features::{LATEST, RETENTION};
use super::name_pattern::GROUP_ANONYMOUS_BOT;
use super::{Db, DbError};
use crate::feedback::{Label, Sample, Signal, Signals};
use crate::learner_features::{BIO_AD, BIO_DEST, CHANNEL_DEST, HAS_BIO, HAS_CHANNEL};

#[cfg(test)]
mod tests;

// A confirmed message carries no moderator-removal marker. Require the current ban,
// its human case and the corresponding freeze, including the learner-card write order.
const CONFIRMED: &str = "
    f.outcome='confirmed_ad' AND f.outcome_at>?1 AND f.outcome_at<=?2
    AND b.join_rule_id IS NULL AND b.by_id>0 AND b.by_id NOT IN (f.user_id,?5,777000,136817688)
    AND b.banned_at BETWEEN t.observed_at AND f.outcome_at
    AND EXISTS (SELECT 1 FROM cases x WHERE (x.chat_id,x.user_id)=(f.chat_id,f.user_id)
        AND x.state='confirmed' AND x.decided_by=b.by_id AND x.created_at>=t.observed_at
        AND x.decided_at BETWEEN x.created_at AND f.outcome_at AND (
            (b.banned_at=f.frozen_at AND b.banned_at>=x.created_at AND x.decided_at=f.outcome_at)
            OR (x.created_at=x.decided_at AND x.decided_at=f.frozen_at AND b.banned_at<=f.frozen_at
                AND EXISTS (SELECT 1 FROM learner_reviews v
                    WHERE (v.chat_id,v.user_id,v.message_id)=(x.chat_id,x.user_id,x.message_id)
                      AND v.state='confirmed' AND v.created_at BETWEEN t.observed_at AND b.banned_at))))";

// ?1 = cutoff, ?2 = now, ?3 = source group, ?4 = join profile lifetime, ?5 = anonymous service account.
pub(super) fn labelled_sql() -> String {
    format!(
        "WITH {cases}, regular AS MATERIALIZED (
            SELECT user_id,episode,trusted,coalesce(activity_at,pass_at) AS at FROM ({eligible})
            WHERE mature OR (trusted AND activity_at IS NOT NULL)
        ), candidates AS (
            SELECT user_id FROM regular
            UNION SELECT user_id FROM learner_feedback_receipts WHERE chat_id=?3 AND at>?1 AND at<=?2
            UNION SELECT user_id FROM learner_member_features WHERE chat_id=?3 AND outcome_at>?1 AND outcome_at<=?2
            UNION SELECT user_id FROM sessions WHERE chat_id=?3 AND kind='direct' AND status='passed'
                AND reason GLOB 'admin*:*' AND decided_at>?1 AND decided_at<=?2
            UNION SELECT user_id FROM cases WHERE chat_id=?3 AND state='legit' AND decided_at>?1 AND decided_at<=?2
            UNION SELECT user_id FROM learner_reviews WHERE chat_id=?3 AND state='not_ad'
        ), subjects AS MATERIALIZED (
            SELECT f.chat_id,f.user_id,f.episode,
                max(?1+1,coalesce(f.joined_at,m.joined_at,f.requested_at,f.first_post_at,?1+1)) AS observed_at
            FROM candidates c CROSS JOIN learner_member_features f ON f.chat_id=?3 AND f.user_id=c.user_id
            LEFT JOIN members m USING(chat_id,user_id)
            WHERE f.user_id>0 AND f.user_id NOT IN (?5,777000,136817688)
              AND f.expires_at>?2 AND coalesce(f.is_admin,0)=0 AND coalesce(f.native_actor_is_bot,0)=0
              AND f.reversed_at IS NULL AND f.episode=(SELECT episode FROM learner_member_features
                   WHERE chat_id=f.chat_id AND user_id=f.user_id {LATEST})
              AND (m.joined_at IS NULL OR m.joined_at<=coalesce(f.joined_at,f.first_post_at,0))
              AND NOT EXISTS (SELECT 1 FROM member_joins j WHERE (j.chat_id,j.user_id)=(f.chat_id,f.user_id)
                  AND j.joined_at>coalesce(f.joined_at,f.first_post_at,0))
              AND NOT EXISTS (SELECT 1 FROM join_rule_hits h
                  WHERE (h.chat_id,h.user_id)=(f.chat_id,f.user_id) AND h.action='ban')
        ), decisions AS MATERIALIZED (
            SELECT t.user_id,t.episode,t.observed_at,r.trusted,
                CASE WHEN p.removed=1 AND f.outcome='none' AND p.at BETWEEN t.observed_at AND ?2
                    AND b.banned_at=p.at AND b.by_id>0 AND b.by_id NOT IN (f.user_id,?5,136817688,777000)
                    AND b.join_rule_id IS NULL AND {protections} THEN p.at
                  WHEN p.removed IS NOT 0 AND f.outcome<>'none' AND f.outcome_at>=t.observed_at AND (
                    ({removal}) OR (({CONFIRMED}) AND {protections})
                  ) THEN f.outcome_at END AS removed,
                CASE WHEN f.outcome='none' AND f.outcome_at IS NULL AND f.frozen_at IS NULL
                    AND b.user_id IS NULL AND member.source IS NOT 'left' AND f.left_at IS NULL
                    AND NOT EXISTS (SELECT 1 FROM member_departures d WHERE (d.chat_id,d.user_id)=(?3,t.user_id)
                        AND d.left_at>=t.observed_at)
                    AND NOT EXISTS (SELECT 1 FROM learner_feature_removals r WHERE (r.chat_id,r.user_id)=(?3,t.user_id)
                        AND r.at>=t.observed_at)
                    AND NOT EXISTS (SELECT 1 FROM moderation_mutes mm WHERE (mm.chat_id,mm.user_id)=(?3,t.user_id))
                    AND NOT EXISTS (SELECT 1 FROM cases x WHERE (x.chat_id,x.user_id)=(?3,t.user_id)
                        AND x.state NOT IN ('legit','deleted_legit') AND (x.created_at>?1 OR x.decided_at>?1))
                  THEN (SELECT min(released_at) FROM ({release}
                        UNION ALL SELECT p.at WHERE p.removed=0 AND p.at BETWEEN t.observed_at AND ?2))
                  END AS released,
                CASE WHEN p.user_id IS NULL AND r.at>?1 AND r.at<=?2 AND NOT EXISTS (SELECT 1 FROM sessions s
                        WHERE (s.chat_id,s.user_id)=(?3,t.user_id) AND s.status='passed'
                          AND s.reason GLOB 'admin*:*' AND s.decided_at>?1)
                    AND NOT EXISTS (SELECT 1 FROM cases x WHERE (x.chat_id,x.user_id)=(?3,t.user_id)
                        AND (x.created_at>?1 OR x.decided_at>?1))
                  THEN r.at END AS ordinary
            FROM subjects t CROSS JOIN learner_member_features f USING(chat_id,user_id,episode)
            LEFT JOIN members member USING(chat_id,user_id) LEFT JOIN bans b USING(chat_id,user_id)
            LEFT JOIN regular r USING(user_id,episode)
            LEFT JOIN learner_feedback_receipts p USING(chat_id,user_id,episode)
        ), labelled AS MATERIALIZED (
            SELECT f.*,coalesce(d.released,d.removed,d.ordinary) AS event_at,
                CASE WHEN d.released IS NOT NULL THEN 1 WHEN d.removed IS NOT NULL THEN 2 ELSE 0 END AS label,
                d.observed_at AS start,d.trusted AS regular_trusted,
                min(coalesce(d.released,d.removed,?2),coalesce(f.frozen_at,?2),coalesce(f.actioned_at,?2)) AS cutoff
            FROM decisions d CROSS JOIN learner_member_features f
                ON f.chat_id=?3 AND f.user_id=d.user_id AND f.episode=d.episode
            WHERE coalesce(d.released,d.removed,d.ordinary) IS NOT NULL
        )",
        cases = feedback_cases(),
        eligible = eligible_sql(),
        removal = removal_sql(),
        release = release_sql(),
        protections = removal_protections("b.banned_at"),
    )
}

fn samples_sql() -> String {
    format!(
        "{}, observations(user_id,at,priority,premium,script,styled,username,name_kind,emoji,status,photo,bio,channel,shared) AS (
            SELECT user_id,joined_at,1,join_is_premium,join_name_script,join_name_styled,join_has_username,
                join_name_kind,join_name_emoji_hmac,
                CASE WHEN timely THEN join_status_rule END,CASE WHEN timely THEN join_photo_bucket END,
                CASE WHEN timely THEN join_bio_flags END,CASE WHEN timely THEN join_pchat_flags END,
                CASE WHEN timely THEN join_shared_avatar END
            FROM (SELECT *, direct_gate_at=joined_at AND join_profile_fetched_at BETWEEN joined_at
                      AND min(joined_at+?4,cutoff) AS timely FROM labelled)
            WHERE joined_at BETWEEN start AND cutoff
            UNION ALL
            SELECT user_id,profile_fetched_at,2,
                json_extract(join_control_profile,'$.is_premium'),json_extract(join_control_profile,'$.name_script'),
                json_extract(join_control_profile,'$.name_styled'),json_extract(join_control_profile,'$.has_username'),
                json_extract(join_control_profile,'$.name_kind'),json_extract(join_control_profile,'$.name_emoji_hmac'),
                json_extract(join_control_profile,'$.status_rule'),json_extract(join_control_profile,'$.photo_bucket'),
                json_extract(join_control_profile,'$.bio_flags'),json_extract(join_control_profile,'$.pchat_flags'),
                json_extract(join_control_profile,'$.shared_avatar')
            FROM labelled WHERE profile_fetched_at BETWEEN start AND cutoff
              AND profile_fetch_kind IN ('first_post','pointer','sample')
              AND CASE WHEN json_valid(join_control_profile) THEN
                  json_extract(join_control_profile,'$.identity_at') BETWEEN start AND profile_fetched_at END
            UNION ALL
            SELECT p.user_id,p.observed_at,3,p.is_premium,p.name_script,p.name_styled,p.has_username,
                p.name_kind,p.name_emoji_hmac,p.status_rule,p.photo_bucket,p.bio_flags,p.pchat_flags,NULL
            FROM labelled f CROSS JOIN learner_control_profiles p USING(chat_id,user_id,episode)
            WHERE p.observed_at BETWEEN f.start AND f.cutoff
            UNION ALL
            SELECT user_id,identity_at,0,is_premium,name_script,name_styled,has_username,name_kind,
                NULL,NULL,NULL,NULL,NULL,NULL
            FROM labelled WHERE identity_at BETWEEN start AND cutoff
        ), ranked AS (
            SELECT *,row_number() OVER(PARTITION BY user_id ORDER BY priority>0 DESC, at DESC,priority DESC) AS n
            FROM observations
        )
        SELECT r.user_id,l.event_at,l.label,r.premium,r.script,r.styled,r.username,r.name_kind,r.emoji,
               r.status,r.photo,r.bio,r.channel,r.shared
        FROM ranked r JOIN labelled l USING(user_id) WHERE n=1 ORDER BY r.user_id",
        labelled_sql(),
    )
}

fn sample(row: &Row<'_>) -> rusqlite::Result<Sample> {
    let number = |i: usize| -> rusqlite::Result<Option<i64>> { Ok(row.get_ref(i)?.as_i64().ok()) };
    let flag = |i| -> rusqlite::Result<Option<bool>> {
        Ok(match number(i)? {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        })
    };
    let mut signals = Signals::default();
    signals.set(Signal::Premium, flag(3)?);
    signals.set(
        Signal::Latin,
        match row.get_ref(4)?.as_str().ok() {
            Some("latin_only") => Some(true),
            Some("styled_latin" | "cjk" | "mixed" | "emoji_only") => Some(false),
            _ => None,
        },
    );
    signals.set(Signal::Styled, flag(5)?);
    signals.set(Signal::NoUsername, flag(6)?.map(|has| !has));
    signals.set(
        Signal::PromoName,
        match row.get_ref(7)?.as_str().ok() {
            Some("promo") => Some(true),
            Some("caps" | "words" | "other") => Some(false),
            _ => None,
        },
    );
    signals.set(
        Signal::NameEmoji,
        match row.get_ref(8)?.as_str().ok() {
            Some("") => Some(false),
            Some(value)
                if value.len() == 32
                    && value.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    && value.bytes().any(|b| b != b'0') =>
            {
                Some(true)
            }
            _ => None,
        },
    );
    // A nonempty, unmatched Telegram status is unknown, not a known negative.
    signals.set(Signal::Status, number(9)?.filter(|v| *v >= 0).map(|v| v > 0));
    let absent = match row.get_ref(10)?.as_str().ok() {
        Some("0") => Some(true),
        Some("1" | "2+") => Some(false),
        _ => None,
    };
    signals.set(Signal::NoAvatar, absent);
    signals.set(Signal::SharedAvatar, flag(13)?);
    if let Some(flags @ (0 | 1 | 3 | 5 | 7)) = number(11)? {
        for (signal, bit) in [
            (Signal::HasBio, HAS_BIO),
            (Signal::BioDestination, BIO_DEST),
            (Signal::BioAd, BIO_AD),
        ] {
            signals.set(signal, Some(flags & i64::from(bit) != 0));
        }
    }
    if let Some(flags @ (0 | 1 | 3)) = number(12)? {
        signals.set(Signal::HasChannel, Some(flags & i64::from(HAS_CHANNEL) != 0));
        signals.set(Signal::ChannelDestination, Some(flags & i64::from(CHANNEL_DEST) != 0));
    }
    Ok(Sample {
        user: row.get(0)?,
        at: row.get(1)?,
        label: match row.get::<_, i64>(2)? {
            0 => Label::Regular,
            1 => Label::Released,
            2 => Label::Removed,
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
        signals,
    })
}

impl Db {
    pub(crate) async fn feedback_samples(&self, chat: i64, now: i64) -> Result<Vec<Sample>, DbError> {
        if chat >= 0 || now <= 0 {
            return Ok(Vec::new());
        }
        self.call(move |conn| {
            // One SQLite statement owns one consistent read snapshot.
            let mut stmt = conn.prepare_cached(&samples_sql())?;
            let rows = stmt.query_map(
                params![
                    now.saturating_sub(RETENTION),
                    now,
                    chat,
                    JOIN_PROFILE_MAX_AGE,
                    GROUP_ANONYMOUS_BOT
                ],
                sample,
            )?;
            let mut samples = Vec::new();
            for row in rows {
                let value = row?;
                if value.signals != Signals::default() {
                    samples.push(value);
                }
            }
            Ok(samples)
        })
        .await
    }
}
