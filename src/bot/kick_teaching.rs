//! Bounded, best-effort review of recent samples after a verified human removal.

use std::time::Duration;

use tokio::time::timeout;

use super::dispatch::Dispatcher;
use crate::kick_history;
use crate::teaching::Scope;
use crate::tg::types::{Chat, Message, User};

const MAX_JOBS: usize = 4;
const JOB_SECONDS: i64 = 120;

pub(super) struct KickAuthor {
    pub(super) id: i64,
    // Local exemptions only. Never include these aliases in a judge request.
    pub(super) aliases: Vec<String>,
    pub(super) bio: Option<String>,
}

fn fresh(at: i64, now: i64) -> bool {
    // getChat returns the current profile. Allow five seconds of clock skew.
    at > 0 && (-5..=60).contains(&now.saturating_sub(at))
}

impl Dispatcher {
    pub(super) fn can_collect_removal(&self, chat: i64, at: i64) -> bool {
        fresh(at, self.clock.unix_seconds())
            && (crate::status::scanning(&self.settings, chat).is_some() || kick_history::enabled(&self.settings, chat))
    }

    // The caller verified the moderator and holds the removed user's lock.
    pub(super) async fn collect_removal(&self, chat: &Chat, user: &User, at: i64, reply: Option<&Message>) {
        let Ok(member) = self.db.get_member(chat.id, user.id).await else {
            return;
        };
        if user.id == self.bot.id
            || !fresh(at, self.clock.unix_seconds())
            || member.and_then(|m| m.joined_at).is_some_and(|join| join > at)
        {
            return;
        }

        // Register before the profile lookup so a concurrent withdrawal covers this job too.
        let teaching = if self.moderation.judge.is_some()
            && kick_history::enabled(&self.settings, chat.id)
            && let Some(scope) = Scope::source(&self.settings, chat.id)
        {
            match self.db.begin_kick_teaching(&scope, chat.id, user.id, at).await {
                Ok(job) => job.map(|job| (scope, job)),
                Err(error) => {
                    tracing::warn!(%error, "could not register kick teaching");
                    None
                }
            }
        } else {
            None
        };

        // A failed profile lookup must not discard message samples. Emoji learning
        // also runs without a judge, independently of the background task limit.
        let mut author = KickAuthor {
            id: user.id,
            aliases: user.username.iter().cloned().collect(),
            bio: None,
        };
        if crate::status::scanning(&self.settings, chat.id).is_some()
            && let Ok(Ok(profile)) = timeout(Duration::from_secs(3), self.bot.profile_chat(user.id)).await
            && profile.id == user.id
            && profile.kind == "private"
            && fresh(at, self.clock.unix_seconds())
        {
            if let Some(emoji) = crate::status::emoji(&profile, user.id, self.clock.unix_seconds())
                && let Err(error) = crate::status::record(&self.db, &self.settings, chat.id, user.id, emoji, at).await
            {
                tracing::warn!(%error, "could not record removed member's status");
            }
            author.aliases.extend(profile.username);
            if let Some(active) = profile.raw["active_usernames"].as_array() {
                author
                    .aliases
                    .extend(active.iter().filter_map(|alias| alias.as_str()).map(str::to_owned));
            }
            if self.settings.llm_bio_enabled_for(chat.id) {
                author.bio = profile.bio.filter(|text| !text.trim().is_empty());
            }
        }
        let Some((scope, job)) = teaching else {
            return;
        };
        let history = &self.moderation.kick_history;
        let mut items = history.recent(chat.id, user.id, at);
        if let Some(reply) = reply
            && reply.chat.id == chat.id
            && reply.from.as_ref().is_some_and(|sender| sender.id == user.id)
        {
            // A sensitive or superseded reply must not revive an older cached version.
            items.retain(|item| item.message_id != reply.message_id);
            if let Ok(revision) = self.db.latest_revision(chat.id, reply.message_id).await
                && revision.is_none_or(|rev| {
                    rev.user_id == Some(user.id)
                        && rev.sender_chat_id.is_none()
                        && rev.date == reply.date
                        && rev.edit_date <= reply.edit_date
                })
                && let Some(item) = history.reply(&self.settings, reply, at)
            {
                items.push(item);
            }
        }
        if items.is_empty() && author.bio.is_none() {
            return;
        }
        let remaining = at.saturating_add(JOB_SECONDS).saturating_sub(self.clock.unix_seconds());
        if remaining <= 0 {
            return;
        }
        let mut tasks = self.kick_tasks.lock().expect("kick tasks lock poisoned");
        while let Some(result) = tasks.try_join_next() {
            if result.is_err() {
                tracing::warn!("kick teaching task failed");
            }
        }
        if tasks.len() >= MAX_JOBS {
            tracing::warn!("kick teaching at capacity");
            return;
        }
        let (dispatcher, chat) = (self.clone(), chat.clone());
        tasks.spawn(async move {
            let work = dispatcher.judge_kick_samples(&scope, job, &chat, &author, items);
            if timeout(Duration::from_secs(remaining.min(JOB_SECONDS) as u64), work)
                .await
                .is_err()
            {
                tracing::warn!("kick teaching timed out");
            }
        });
    }

    pub(crate) async fn stop_kick_teaching(&self) {
        let mut tasks = std::mem::take(&mut *self.kick_tasks.lock().expect("kick tasks lock poisoned"));
        tasks.shutdown().await;
    }

    #[cfg(feature = "lab")]
    pub async fn wait_for_kick_teaching(&self) {
        let mut tasks = std::mem::take(&mut *self.kick_tasks.lock().expect("kick tasks lock poisoned"));
        while let Some(result) = tasks.join_next().await {
            result.expect("kick teaching task failed");
        }
    }
}
