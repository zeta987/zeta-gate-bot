//! Telegram update dispatch, join flow, /kick /unban /help, admin cards and zh-TW texts.

mod card_identity;
mod cards;
mod commands;
mod dispatch;
mod join;
mod join_rule_actions;
mod kick_judge;
mod kick_picker;
mod kick_teaching;
mod learner;
mod learner_review;
mod probe;
mod profile_attribution_test;
mod sweep;
pub(crate) mod targets;
mod teaching;
pub mod texts;
mod unban;
mod unban_owner;

pub use dispatch::Dispatcher;
pub use join::missing_rights;
pub(crate) use join_rule_actions::append_join_rule_buttons;
pub(crate) use kick_judge::rotated_bio_sample;
pub(crate) use learner::learner_digest_markup;
pub(crate) use learner_review::flush_learner_reviews;
