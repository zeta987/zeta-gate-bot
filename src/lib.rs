//! zeta-gate: a Telegram join gate backed by a self-hosted Cap instance, with a
//! post-join spam analysis layer.

pub mod app;
mod avatar;
mod avatar_model;
mod avatar_weights;
pub mod bot;
pub mod clock;
pub mod config;
pub mod db;
pub mod error;
mod feature_rules;
mod feedback;
pub mod gate;
mod join_rules;
pub mod judge;
mod kick_history;
mod learner;
mod learner_features;
pub mod locale;
pub mod model;
pub mod moderation;
pub mod spam;
mod status;
mod teaching;
pub mod tg;
pub mod web;
