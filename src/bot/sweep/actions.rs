use std::time::Duration;

use tokio::time::{Instant, timeout};

use crate::config::ModerationMode;
use crate::db::probe::PROBE_KICK_SECONDS;
use crate::db::sweep_state::{SWEEP_TTL, SweepAction, SweepBatch, SweepCandidate, SweepTargetResult};
use crate::learner_features::Event;
use crate::tg::TgError;

use super::super::probe::{ordinary_probe_member, verified_kick_time};
use super::Dispatcher;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const ACTION_TIMEOUT: Duration = Duration::from_secs(10);

impl Dispatcher {
    pub(super) async fn apply_sweep_target(
        &self,
        claimed: &SweepBatch,
        candidate: &SweepCandidate,
        action: SweepAction,
        decided_at: i64,
    ) -> SweepTargetResult {
        let batch = claimed.id;
        let chat = claimed.source_chat_id;
        let actor = claimed.actor_id;
        let created_at = claimed.created_at;
        // A partial claim leaves the original card live. Time this operation from
        // the button decision while checking clearances from the original card.
        let in_time = || (decided_at..decided_at.saturating_add(SWEEP_TTL)).contains(&self.clock.unix_seconds());
        let user = candidate.user_id;
        let _guard = self.verifier.user_lock(chat, user).await;
        // A separate owner command may have completed the ban while we waited for this lock.
        let reserved = || self.db.sweep_button_reserved(batch, user, action);
        if !in_time()
            || !matches!(reserved().await, Ok(true))
            || actor <= 0
            || user <= 0
            || actor == user
            || user == self.bot.id
            || !self.settings.chat_allowed(chat)
            || self.settings.moderation_mode_for(chat) == ModerationMode::Off
            || candidate.nomination.is_some()
                && (self.settings.is_profile_attribution_test_chat(chat) || !self.is_review_owner(actor, true).await)
            || !self.sweep_target_is_current(batch, chat, created_at, candidate).await
            || !matches!(
                timeout(LOOKUP_TIMEOUT, self.has_current_moderation_rights(chat, actor)).await,
                Ok(true)
            )
            || !matches!(
                timeout(LOOKUP_TIMEOUT, self.has_current_moderation_rights(chat, self.bot.id)).await,
                Ok(true)
            )
        {
            return SweepTargetResult::Skipped;
        }

        let began = Instant::now();
        let (mut result, permanent_target) = match action {
            SweepAction::Kick => {
                let Ok(Ok((member, date))) = timeout(LOOKUP_TIMEOUT, self.bot.probe_kick_member(chat, user)).await
                else {
                    return SweepTargetResult::Skipped;
                };
                if !ordinary_probe_member(&member, user) {
                    return SweepTargetResult::Skipped;
                }
                let Some(now) = verified_kick_time(date, self.clock.now(), began.elapsed()) else {
                    return SweepTargetResult::Skipped;
                };
                let Some(until) = now.checked_add(PROBE_KICK_SECONDS) else {
                    return SweepTargetResult::Skipped;
                };
                if !self.sweep_target_is_current(batch, chat, created_at, candidate).await
                    || !matches!(reserved().await, Ok(true))
                    || !in_time()
                {
                    return SweepTargetResult::Skipped;
                }
                if verified_kick_time(date, self.clock.now(), began.elapsed())
                    .is_none_or(|send_at| until.saturating_sub(send_at) <= 30 + ACTION_TIMEOUT.as_secs() as i64)
                {
                    return SweepTargetResult::Skipped;
                }
                let result =
                    action_result(timeout(ACTION_TIMEOUT, self.bot.ban_chat_member(chat, user, Some(until))).await);
                (result, None)
            }
            SweepAction::Ban => {
                let Ok(Ok(member)) = timeout(LOOKUP_TIMEOUT, self.bot.get_chat_member(chat, user)).await else {
                    return SweepTargetResult::Skipped;
                };
                if !ordinary_probe_member(&member, user)
                    || !self.sweep_target_is_current(batch, chat, created_at, candidate).await
                    || !matches!(reserved().await, Ok(true))
                    || !in_time()
                {
                    return SweepTargetResult::Skipped;
                }
                let result = action_result(timeout(ACTION_TIMEOUT, self.bot.ban_chat_member(chat, user, None)).await);
                (result, Some(member.user))
            }
        };
        if result != SweepTargetResult::Succeeded {
            return result;
        }
        // Exact attribution must survive the clock ticking while SQLite commits the record.
        let at = self.clock.unix_seconds();
        if let Some(target) = permanent_target {
            if let Err(error) = self.record_member_ban(chat, &target, Some(actor), at).await {
                tracing::warn!(%error, "could not record a confirmed sweep ban");
                result = SweepTargetResult::SucceededWithoutRecord;
            }
        } else {
            match self.db.record_sweep_kick_time(batch, user, at).await {
                Ok(true) => {}
                Ok(false) => tracing::warn!("no matching reservation for a confirmed sweep kick"),
                Err(error) => tracing::warn!(%error, "could not record a confirmed sweep kick time"),
            }
        }
        self.capture_feature(chat, user, at, Event::Outcome("admin_kick")).await;
        result
    }

    pub(super) async fn sweep_target_is_current(
        &self,
        batch: i64,
        chat: i64,
        created_at: i64,
        candidate: &SweepCandidate,
    ) -> bool {
        let user = candidate.user_id;
        if candidate.nomination.is_some() {
            let now = self.clock.unix_seconds();
            return !self.verifier.is_joining(chat, user)
                && self
                    .db
                    .nominated_member_eligible(chat, user, now)
                    .await
                    .is_ok_and(|eligible| eligible)
                && self
                    .db
                    .sweep_target_generation_is_current(batch, user)
                    .await
                    .is_ok_and(|current| current);
        }
        !self.verifier.is_joining(chat, user)
            && self
                .db
                .sweep_target_generation_is_current(batch, user)
                .await
                .is_ok_and(|current| current)
            && self
                .db
                .sweep_has_clearance_since(chat, user, created_at)
                .await
                .is_ok_and(|clear| !clear)
            && self
                .db
                .active_session(chat, user)
                .await
                .is_ok_and(|session| session.is_none())
            && self
                .db
                .member_meta(chat, user)
                .await
                .is_ok_and(|meta| !meta.approved && meta.clean_msgs < 3)
            && self.db.get_member(chat, user).await.is_ok_and(|member| {
                member.is_some_and(|member| {
                    member.source.as_deref() != Some("left")
                        && member.joined_at == candidate.joined_at
                        && member.joined_at.is_none_or(|joined| {
                            joined
                                > self
                                    .clock
                                    .unix_seconds()
                                    .saturating_sub(30 * crate::learner_features::DAY)
                        })
                })
            })
    }
}

fn action_result(response: Result<Result<bool, TgError>, tokio::time::error::Elapsed>) -> SweepTargetResult {
    match response {
        Ok(Ok(true)) => SweepTargetResult::Succeeded,
        Ok(Ok(false)) => SweepTargetResult::Failed,
        Ok(Err(error)) if (400..500).contains(&error.code) => SweepTargetResult::Failed,
        _ => SweepTargetResult::Uncertain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_refusal_is_distinct_from_uncertain_delivery() {
        assert_eq!(action_result(Ok(Ok(false))), SweepTargetResult::Failed);
        assert_eq!(
            action_result(Ok(Err(TgError::new(403, "forbidden")))),
            SweepTargetResult::Failed
        );
        assert_eq!(
            action_result(Ok(Err(TgError::new(503, "unavailable")))),
            SweepTargetResult::Uncertain
        );
        assert_eq!(action_result(Ok(Ok(true))), SweepTargetResult::Succeeded);
    }
}
