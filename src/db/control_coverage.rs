//! Lookup coverage only. Training and activation still check their own eligibility.

use std::collections::HashMap;

use rusqlite::params;

use super::learner_features::{LATEST, RETENTION};
use super::{Db, DbError};
use crate::avatar_model::MODEL_SHA256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ControlCoverage {
    pub checked: i64,
    pub absent: i64,
    pub unknown: i64,
    pub classified: i64,
}

impl Db {
    pub(crate) async fn control_coverage(&self, now: i64) -> Result<HashMap<i64, ControlCoverage>, DbError> {
        self.call(move |conn| {
            conn.prepare_cached(&format!(
                "WITH recent AS (
                     SELECT p.chat_id,p.user_id,p.episode,p.status_rule,p.style,p.model_sha256,
                         row_number() OVER (PARTITION BY p.chat_id,p.user_id ORDER BY p.observed_at DESC,p.episode DESC) AS n
                     FROM learner_control_profiles p WHERE p.observed_at>?1 AND p.observed_at<=?2
                 )
                 SELECT p.chat_id,count(*),count(*) FILTER (WHERE p.status_rule=0),
                     count(*) FILTER (WHERE p.status_rule IS NULL),
                     count(*) FILTER (WHERE p.style IS NOT NULL AND p.model_sha256=?3)
                 FROM recent p JOIN learner_member_features f USING(chat_id,user_id,episode)
                 LEFT JOIN members m USING(chat_id,user_id)
                 WHERE p.n=1 AND m.source IS NOT 'left' AND f.expires_at>?2 AND f.left_at IS NULL AND f.outcome='none'
                   AND coalesce(f.is_admin,0)=0 AND f.reversed_at IS NULL
                   AND f.episode=(SELECT episode FROM learner_member_features
                       WHERE chat_id=p.chat_id AND user_id=p.user_id {LATEST})
                 GROUP BY p.chat_id"
            ))?
            .query_map(params![now.saturating_sub(RETENTION), now, MODEL_SHA256], |row| {
                Ok((row.get(0)?, ControlCoverage {
                    checked: row.get(1)?,
                    absent: row.get(2)?,
                    unknown: row.get(3)?,
                    classified: row.get(4)?,
                }))
            })?
            .collect()
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn latest_current_checks_are_scoped_and_unknown_is_not_absent() {
        const NOW: i64 = 5_000_000;
        let db = Db::open(":memory:").await.unwrap();
        assert!(db.control_coverage(NOW).await.unwrap().is_empty());
        db.call(|conn| {
            conn.execute(
                "WITH members(chat,user,ep) AS (VALUES
                     (-100111,1,1),(-100111,2,1),(-100111,3,1),(-100111,4,1),(-100111,4,2),
                     (-100111,5,1),(-100111,6,1),(-100111,7,1),(-100111,8,1),(-100222,1,1))
                 INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,updated_at,expires_at,left_at)
                 SELECT chat,user,ep,ep,?1,?1+(user<>5),CASE WHEN user=6 THEN ?1 END FROM members",
                [NOW],
            )?;
            conn.execute(
                "WITH observations(chat,user,at,rule,model) AS (VALUES
                     (-100111,1,?1-1,0,?3),(-100111,1,?1,NULL,NULL),
                     (-100111,2,?1,0,?3),(-100111,3,?1,17,'old'),
                     (-100111,4,?1-1,0,NULL),(-100111,5,?1,0,NULL),(-100111,6,?1,0,NULL),
                     (-100111,7,?1-?2,0,NULL),(-100111,8,?1+1,0,NULL),(-100222,1,?1,0,NULL))
                 INSERT INTO learner_control_profiles(chat_id,user_id,episode,observed_at,status_rule,
                     photo_bucket,avatar_hmac,style,model_sha256,has_username,is_premium,name_kind,name_script,name_styled)
                 SELECT chat,user,1,at,rule,'1',lower(hex(zeroblob(16))),
                     CASE WHEN model IS NOT NULL THEN 'anime' END,model,0,0,'other','cjk',0 FROM observations",
                params![NOW, RETENTION, MODEL_SHA256],
            )?;
            Ok(())
        }).await.unwrap();
        let coverage = db.control_coverage(NOW).await.unwrap();
        assert_eq!(coverage.len(), 2);
        assert_eq!(
            coverage[&-100111],
            ControlCoverage {
                checked: 3,
                absent: 1,
                unknown: 1,
                classified: 1
            }
        );
        assert_eq!(
            coverage[&-100222],
            ControlCoverage {
                checked: 1,
                absent: 1,
                unknown: 0,
                classified: 0
            }
        );
    }
}
