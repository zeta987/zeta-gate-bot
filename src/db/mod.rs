//! SQLite access on one worker connection shared by all cloned handles.

mod account;
pub(crate) mod avatar_styles;
mod central_kick;
pub(crate) mod control_coverage;
mod control_profiles;
pub(crate) mod feature_rules;
mod feedback;
mod feedback_guard;
pub(crate) mod feedback_messages;
pub(crate) mod feedback_receipts;
mod gate;
pub(crate) mod join_rules;
pub mod judge;
pub(crate) mod learned_names;
pub(crate) mod learner;
pub(crate) mod learner_features;
mod members;
mod migrate;
pub mod moderation;
mod name_controls;
pub(crate) mod name_history;
pub(crate) mod name_pattern;
mod passer_history;
mod permissions;
pub(crate) mod probe;
mod raid;
pub mod registry;
mod review_copy;
mod sessions;
pub(crate) mod status;
pub(crate) mod sweep_scoring;
pub(crate) mod sweep_state;
mod teaching;

use std::path::Path;

use tokio_rusqlite::Connection;

pub use self::account::ConfirmedDestinations;
pub(crate) use self::gate::RejectionSource;
pub use self::gate::{CapSlot, ReviewClaim, ReviewRequest};
pub use self::members::{BanRecord, KickPrompt, Member};
pub use self::permissions::{PermissionAction, PermissionActionResult};
pub use self::raid::Raid;
pub use self::sessions::{ACTIVE, NewSession, Session, SessionCounter, Transition};
pub(crate) use self::teaching::{KickJob, TeachingListItem};

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("could not create the database directory: {0}")]
    Directory(#[from] std::io::Error),
    #[error("could not open the database: {0}")]
    Open(#[from] rusqlite::Error),
    #[error("database operation failed: {0}")]
    Operation(#[from] tokio_rusqlite::Error),
    #[error("could not encode session flags: {0}")]
    Flags(#[from] serde_json::Error),
    #[error("learner task failed: {0}")]
    LearnerTask(#[from] tokio::task::JoinError),
    #[error("could not decode a learner pattern: {0}")]
    LearnerPattern(serde_json::Error),
}

#[derive(Clone, Debug)]
pub struct Db {
    connection: Connection,
    feature_work: tokio::sync::mpsc::UnboundedSender<feature_rules::Work>,
    learner_matcher: std::sync::Arc<tokio::sync::Mutex<learner::MatcherCache>>,
    feedback_messages: std::sync::Arc<tokio::sync::Mutex<feedback_messages::Cache>>,
    join_rule_matcher: std::sync::Arc<tokio::sync::Mutex<Option<std::sync::Arc<[join_rules::LiveJoinRule]>>>>,
    pub(crate) learner_delivery: std::sync::Arc<tokio::sync::Mutex<()>>,
    teaching_cache: std::sync::Arc<tokio::sync::Mutex<teaching::Cache>>,
    pub(crate) teaching_guard: std::sync::Arc<tokio::sync::RwLock<()>>,
}

impl Db {
    async fn connect(path: &Path, flags: rusqlite::OpenFlags) -> Result<Self, DbError> {
        let (feature_work, changes) = tokio::sync::mpsc::unbounded_channel();
        let db = Self {
            connection: Connection::open_with_flags(path, flags).await?,
            feature_work,
            learner_matcher: Default::default(),
            feedback_messages: Default::default(),
            join_rule_matcher: Default::default(),
            learner_delivery: Default::default(),
            teaching_cache: Default::default(),
            teaching_guard: Default::default(),
        };
        tokio::spawn(feature_rules::run(db.connection.clone(), changes));
        Ok(db)
    }

    /// Use the running service's initialized database without migrations or adoption jobs.
    pub(crate) async fn for_maintenance(path: &Path) -> Result<Self, DbError> {
        let db = Self::connect(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE).await?;
        db.call(|conn| {
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            conn.pragma_update(None, "foreign_keys", true)
        })
        .await?;
        Ok(db)
    }

    /// Resolve the original review locally. No account IDs or raw text go into maintenance output.
    pub(crate) async fn confirmed_review(
        &self,
        chat: i64,
        admin: i64,
        card: i64,
        bio: String,
    ) -> Result<Option<review_copy::ConfirmedReview>, DbError> {
        self.call(move |conn| review_copy::confirmed(conn, chat, admin, card, &bio))
            .await
    }

    #[cfg(test)]
    async fn seed_confirmed_profile(&self, bio: &str) {
        let fingerprint = crate::learner_features::hashed(&[4; 32], b"bio", bio);
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO learner_feature_chat_keys VALUES (-100111,?,1)",
                [vec![4u8; 32]],
            )?;
            conn.execute_batch(
                r#"INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason,flags)
                   VALUES ('test','direct',-100111,42,'failed',10,50,20,'admin:7','["status:2","-100222","8","10"]');
                   INSERT INTO bans(chat_id,user_id,banned_at,by_id) VALUES (-100111,42,20,7);"#,
            )?;
            conn.execute(
                r#"INSERT INTO learner_member_features(chat_id,user_id,episode,has_username,is_premium,bio_hmac,
                   outcome,outcome_at,profile_fetch_kind,profile_fetched_at,join_control_profile,expires_at,updated_at)
                   VALUES(-100111,42,1,1,0,?,'admin_kick',20,'outcome',21,'{"bio_flags":3}',100,21)"#,
                [fingerprint],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    /// Open or create a database and apply the required migrations before returning it.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let db = Self::connect(path, rusqlite::OpenFlags::default()).await?;
        db.call(migrate::apply).await?;
        if let Err(error) = db.call(learner::migrate).await {
            tracing::warn!(%error, "could not migrate learner tables");
        } else if let Err(error) = db.learner_adopt_examples().await {
            tracing::warn!(%error, "could not adopt learner examples");
        }
        Ok(db)
    }

    /// Close the shared connection, including for any other handles.
    pub async fn close(self) -> Result<(), DbError> {
        self.connection.close().await?;
        Ok(())
    }

    async fn call<T, F>(&self, run: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        Ok(self.connection.call(run).await?)
    }

    pub async fn prune(&self, now: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            let mut tx = conn.transaction()?;
            let message_cutoff = now.saturating_sub(moderation::REVISION_RETENTION);
            tx.execute("DELETE FROM messages WHERE date<?", [message_cutoff])?;
            tx.execute("DELETE FROM service_messages WHERE date<?", [message_cutoff])?;
            tx.execute(
                "DELETE FROM cap_bindings WHERE created_at<?",
                [now.saturating_sub(6 * 3600)],
            )?;
            tx.execute("DELETE FROM ip_users WHERE at<?", [now.saturating_sub(86400)])?;
            tx.execute("DELETE FROM session_ips WHERE at<?", [now.saturating_sub(86400)])?;
            tx.execute(
                "DELETE FROM review_prompts WHERE at<=?",
                [now.saturating_sub(gate::REVIEW_WINDOW_SECS)],
            )?;
            tx.execute("DELETE FROM cooldowns WHERE until<?", [now])?;
            tx.execute("DELETE FROM gate_strikes WHERE at<?", [now.saturating_sub(8 * 86400)])?;
            raid::prune(&tx, now)?;
            tx.execute(
                "DELETE FROM kick_prompts WHERE created_at<?",
                [now.saturating_sub(86400)],
            )?;
            tx.execute("DELETE FROM failures WHERE at<?", [now.saturating_sub(30 * 86400)])?;
            tx.execute(
                "DELETE FROM permission_actions WHERE status IN ('succeeded','failed','cancelled') AND created_at<?",
                [now.saturating_sub(30 * 86400)],
            )?;
            tx.execute("DELETE FROM moderation_mutes WHERE until_date<=?", [now])?;
            let session_cutoff = now.saturating_sub(30 * 86400);
            let history_ready = passer_history::prune(&mut tx, session_cutoff).unwrap_or_else(|error| {
                tracing::warn!(%error, "could not retain learner passer controls");
                false
            });
            tx.execute(
                "DELETE FROM sessions WHERE status NOT IN ('pending','review') AND created_at<?1
                 AND (unstarted_timeout_at IS NULL OR unstarted_timeout_at<?1)
                 AND (?2 OR NOT (kind='direct' AND status='passed' AND decided_at IS NOT NULL AND decided_at>=?1))",
                rusqlite::params![session_cutoff, history_ready],
            )?;
            registry::prune(&tx, now)?;
            tx.execute(
                "DELETE FROM verification_rejections WHERE NOT EXISTS (
                SELECT 1 FROM sessions WHERE sessions.sid=verification_rejections.sid
            )",
                [],
            )?;
            moderation::prune(&tx, now)?;
            judge::prune(&tx, now)?;
            probe::prune(&tx, now)?;
            status::prune(&tx, now)?;
            teaching::prune(&tx, now)?;
            central_kick::prune(&tx, now)?;
            sweep_state::prune(&tx, now)?;
            tx.commit()
        })
        .await?;
        if let Err(error) = self.learner_prune(now).await {
            tracing::warn!(%error, "could not prune learner tables");
        }
        Ok(())
    }
}

#[cfg(test)]
mod maintenance_tests {
    use super::*;

    #[tokio::test]
    async fn historical_assessment_requires_the_same_material_card_and_current_ban() {
        let db = Db::open(":memory:").await.unwrap();
        let bio = "測試用簡介 https://example.org/profile";
        db.seed_confirmed_profile(bio).await;
        let verify = |admin, card, text: &str| db.confirmed_review(-100111, admin, card, text.to_owned());
        assert_eq!(
            verify(-100222, 8, bio)
                .await
                .unwrap()
                .unwrap()
                .context(true)
                .account_features,
            ["has_username", "emoji_status"]
        );
        for (chat, card, text) in [(-100333, 8, bio), (-100222, 9, bio), (-100222, 8, "another bio")] {
            assert!(verify(chat, card, text).await.unwrap().is_none());
        }
        db.call(|conn| conn.execute("UPDATE bans SET banned_at=23", []))
            .await
            .unwrap();
        assert!(verify(-100222, 8, bio).await.unwrap().is_none());
    }
}
