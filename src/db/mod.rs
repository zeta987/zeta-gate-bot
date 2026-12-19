//! SQLite access on one worker connection shared by all cloned handles.

mod account;
pub(crate) mod feature_rules;
mod gate;
pub(crate) mod join_rules;
pub mod judge;
pub(crate) mod learner;
pub(crate) mod learner_features;
mod members;
mod migrate;
pub mod moderation;
mod passer_history;
mod permissions;
pub(crate) mod probe;
mod raid;
pub mod registry;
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
    join_rule_matcher: std::sync::Arc<tokio::sync::Mutex<Option<std::sync::Arc<[join_rules::LiveJoinRule]>>>>,
    pub(crate) learner_delivery: std::sync::Arc<tokio::sync::Mutex<()>>,
    teaching_cache: std::sync::Arc<tokio::sync::Mutex<teaching::Cache>>,
    pub(crate) teaching_guard: std::sync::Arc<tokio::sync::RwLock<()>>,
}

impl Db {
    /// Open or create a database and apply the required migrations before returning it.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let (feature_work, changes) = tokio::sync::mpsc::unbounded_channel();
        let db = Self {
            connection: Connection::open(path).await?,
            feature_work,
            learner_matcher: Default::default(),
            join_rule_matcher: Default::default(),
            learner_delivery: Default::default(),
            teaching_cache: Default::default(),
            teaching_guard: Default::default(),
        };
        db.call(migrate::apply).await?;
        if let Err(error) = db.call(learner::migrate).await {
            tracing::warn!(%error, "could not migrate learner tables");
        } else if let Err(error) = db.learner_adopt_examples().await {
            tracing::warn!(%error, "could not adopt learner examples");
        }
        tokio::spawn(feature_rules::run(db.connection.clone(), changes));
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
