//! Present-day comparison samples. These must never replace an observation made at join time.

use tokio::time::Instant;

use super::{Identity, Profile, ProfileSource, Request, Worker, emoji, enabled};
use crate::avatar_model::Style;
use crate::db::DbError;
use crate::tg::types::UserProfilePhotos;

fn valid_photos(photos: &UserProfilePhotos) -> bool {
    let Some(items) = photos.raw["photos"].as_array() else {
        return false;
    };
    match photos.raw["total_count"].as_u64() {
        Some(0) => items.is_empty(),
        Some(total) => items.len() as u64 <= total && photos.photos.first().is_some_and(|sizes| !sizes.is_empty()),
        None => false,
    }
}

impl Worker {
    fn control_allowed(&self, request: Request) -> bool {
        let Request { chat, user, .. } = request;
        chat < 0
            && user > 0
            && user != self.bot.id
            && !matches!(user, 1_087_968_824 | 136_817_688 | 777_000)
            && enabled(&self.settings, chat)
            && self.settings.join_rule_enforcement_destination(chat).is_some()
            && !self.settings.is_profile_attribution_test_chat(chat)
    }

    pub(super) async fn fetch_control(&mut self, request: Request) -> Result<(), DbError> {
        let claimed = {
            let Some(_guard) = self.verifier.try_user_lock(request.chat, request.user) else {
                return Ok(());
            };
            let now = self.clock.unix_seconds();
            if !self.control_allowed(request)
                || self.limit.pause > Instant::now()
                || !self
                    .db
                    .claim_control(request, now, self.settings.learner_trusted_sample_per_day)
                    .await?
            {
                return Ok(());
            }
            now
        };
        self.limit.consume(Instant::now(), request.kind);
        let pause = self.limit.pause;
        if let Some((profile, style)) = self.read_control_profile(request).await {
            // Recheck eligibility in the save transaction after any membership updates
            // that raced the Telegram calls. Never hold this lock during network I/O.
            let _guard = self.verifier.user_lock(request.chat, request.user).await;
            if self.control_allowed(request) {
                self.db
                    .save_control(request, claimed, self.clock.unix_seconds(), profile, style)
                    .await?;
            }
        } else if self.limit.pause > pause {
            self.db.release_control(request, claimed).await?;
        }
        Ok(())
    }

    pub(super) async fn read_control_profile(&mut self, request: Request) -> Option<(Profile, Option<Style>)> {
        let Request { chat, user, .. } = request;
        if !self.control_allowed(request) || self.limit.pause > Instant::now() {
            return None;
        }
        let bot = self.bot.clone();
        let member = self.call(request, false, bot.get_chat_member(chat, user)).await?;
        if member.user.id != user
            || member.user.raw["is_bot"] != false
            || member.user.first_name.trim().is_empty()
            || !(member.status == "member" || member.status == "restricted" && member.is_member)
            || member
                .raw
                .get("is_member")
                .is_some_and(|value| value.as_bool() != Some(true))
            || self.limit.pause > Instant::now()
        {
            return None;
        }
        let current = self.call(request, false, bot.profile_chat(user)).await?;
        if current.id != user
            || current.kind != "private"
            || current
                .raw
                .get("is_bot")
                .is_some_and(|value| value.as_bool() != Some(false))
            || current.raw["first_name"].as_str() != Some(member.user.first_name.as_str())
            || ["last_name", "username"].iter().any(|&key| {
                let field = member.user.raw.get(key);
                field.is_some_and(|value| !value.is_string()) || current.raw.get(key) != field
            })
        {
            return None;
        }
        // Worker::call pauses on both slow responses and 429. Only an explicit
        // flood response invalidates a usable identity when the photo lookup fails.
        let mut limited = false;
        let photos = if self.limit.pause > Instant::now() {
            None
        } else {
            self.call(request, false, async {
                bot.profile_photos(user)
                    .await
                    .inspect_err(|error| limited = error.code == 429)
            })
            .await
            .filter(valid_photos)
        };
        if limited {
            return None;
        }
        let mut profile = ProfileSource {
            db: &self.db,
            chat,
            user,
            at: self.clock.unix_seconds(),
        }
        .profile(Some(&current), photos.as_ref(), None)
        .await;
        profile.identity = Some(Identity::from(&member.user));
        profile.complete = photos.is_some();
        if !matches!(request.kind, super::LookupKind::Control(_)) {
            return Some((profile, None));
        }
        let style = match photos.as_ref() {
            Some(photos) if profile.avatar.is_some() && self.limit.pause <= Instant::now() => {
                crate::avatar::control_style(&self.queue, chat, user, photos).await
            }
            _ => None,
        };
        profile.status_rule = emoji::status_rule(
            &self.db,
            &self.settings,
            chat,
            user,
            &current,
            self.clock.unix_seconds(),
        )
        .await;
        Some((profile, style))
    }
}
