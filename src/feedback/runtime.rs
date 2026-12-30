//! Match current observations against feedback from this group only.

use crate::config::{ModerationMode, Settings};
use crate::db::Db;
use crate::learner_features::{self, BIO_AD, BIO_DEST, CHANNEL_DEST, HAS_BIO, HAS_CHANNEL, Identity, Profile};
use crate::tg::types::{Chat, User};

use super::{Assessment, Model, Signal, Signals};

pub(crate) fn enabled(settings: &Settings, chat: i64) -> bool {
    chat < 0
        && settings.learner_on
        && settings.admin_chat_id.is_some_and(|admin| admin != 0 && admin != chat)
        && settings.chat_allowed(chat)
        && !settings.is_profile_attribution_test_chat(chat)
        && matches!(
            settings.moderation_mode_for(chat),
            ModerationMode::Confirmed | ModerationMode::Enforce
        )
}

pub(crate) fn profile_signals(user: &User, profile: &Profile, shared_avatar: Option<bool>) -> Signals {
    let identity = Identity::from(user);
    let mut signals = Signals::default();
    let bio = profile.bio.as_ref().map(|bio| bio.flags);
    let channel = profile.channel_flags;
    signals.set(Signal::Premium, Some(identity.premium));
    signals.set(
        Signal::Latin,
        (identity.script != "unknown").then_some(identity.script == "latin_only"),
    );
    signals.set(Signal::Styled, Some(identity.styled));
    signals.set(Signal::NoUsername, Some(!identity.username));
    signals.set(Signal::NoAvatar, profile.photo_bucket.map(|bucket| bucket == "0"));
    signals.set(Signal::HasBio, bio.map(|flags| flags & HAS_BIO != 0));
    signals.set(Signal::HasChannel, channel.map(|flags| flags & HAS_CHANNEL != 0));
    signals.set(Signal::BioDestination, bio.map(|flags| flags & BIO_DEST != 0));
    signals.set(Signal::BioAd, bio.map(|flags| flags & BIO_AD != 0));
    signals.set(
        Signal::ChannelDestination,
        channel.map(|flags| flags & CHANNEL_DEST != 0),
    );
    signals.set(Signal::SharedAvatar, shared_avatar);
    signals.set(Signal::NameEmoji, identity.name_emoji.map(|name| !name.is_empty()));
    signals.set(Signal::Status, profile.status_rule.map(|rule| rule > 0));
    signals.set(Signal::PromoName, Some(identity.name_kind == "promo"));
    signals
}

pub(crate) async fn profile_assessment(
    db: &Db,
    settings: &Settings,
    chat: i64,
    user: &User,
    profile: Option<&Chat>,
    now: i64,
) -> Option<Assessment> {
    if !enabled(settings, chat)
        || settings.join_rule_enforcement_destination(chat).is_none()
        || !settings.learner_profile_signals
        || !learner_features::enabled(settings, chat)
        || user.id <= 0
        || user.is_bot
        || user.first_name.trim().is_empty()
        || profile.is_some_and(|p| p.id != user.id || p.kind != "private")
        || db.join_rule_exempt(chat, user.id, now).await.ok()?
        || db.feedback_protected(chat, user.id, now).await.ok()?
    {
        return None;
    }
    // Reuse only the gate's current observation. No new Telegram or model lookup.
    let mut observed = Profile::default();
    if let Some(profile) = profile {
        observed = learner_features::sweep_profile(db, chat, user, now, Some(profile), None).await;
        observed.status_rule = learner_features::emoji::status_rule(db, settings, chat, user.id, profile, now).await;
    }
    let signals = profile_signals(user, &observed, None);
    let samples = db
        .feedback_samples(chat, now)
        .await
        .inspect_err(|error| {
            tracing::warn!(%error, "could not read local feedback");
        })
        .ok()?;
    let result = Model::learn(&samples).assess(user.id, signals);
    if result.rule.is_some() && db.feedback_protected(chat, user.id, now).await.ok()? {
        return None;
    }
    Some(result)
}
