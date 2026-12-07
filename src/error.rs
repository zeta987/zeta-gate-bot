//! Errors returned by process-level operations.

use thiserror::Error;

pub use crate::config::SettingsError;
pub use crate::db::DbError;
pub use crate::gate::capd::CapError;
pub use crate::tg::TgError;

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Cap(#[from] CapError),
    #[error(transparent)]
    Telegram(#[from] TgError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("could not initialize the HTTP client")]
    HttpClient(#[source] reqwest::Error),
    #[error("healthcheck request failed")]
    Healthcheck(#[source] reqwest::Error),
    #[error("healthcheck returned HTTP {0}")]
    HealthcheckStatus(reqwest::StatusCode),
    #[error("Telegram bot has no username")]
    BotUsername,
    #[error("invalid LOG_LEVEL")]
    LogLevel,
    #[error("{0} stopped unexpectedly")]
    ServiceStopped(&'static str),
    #[error("service task did not complete: {0}")]
    Task(#[from] tokio::task::JoinError),
}
