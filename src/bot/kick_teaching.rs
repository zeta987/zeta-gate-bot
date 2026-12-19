//! Bounded, best-effort review of recent samples after a verified human removal.

use std::time::Duration;

use tokio::time::timeout;
use tracing::Instrument;

use super::dispatch::Dispatcher;
use crate::config::Settings;
use crate::kick_history;
use crate::spam;
use crate::teaching::Scope;
use crate::tg::types::{Chat, Message, User};

const MAX_JOBS: usize = 4;
const JOB_SECONDS: i64 = 120;

pub(super) enum Removal {
    Command { requested_at: i64 },
    ProfileReview,
    NativeKick,
    NativeBan,
}

pub(super) struct KickAuthor {
    pub(super) id: i64,
    // Local exemptions only. Never include these aliases in a judge request.
    pub(super) aliases: Vec<String>,
    pub(super) bio: Option<String>,
    pub(super) account_features: Vec<&'static str>,
}

fn commercial_name(name: &str) -> bool {
    let normalized = spam::normalization::normalize(name);
    spam::profile_ad_lexicon(&normalized)
        || ["客服", "中转", "代理", "代购", "销售", "接单", "商城", "店铺"]
            .iter()
            .any(|term| normalized.contains(term))
        || normalized.split(|c: char| !c.is_ascii_alphabetic()).any(|word| {
            matches!(
                word,
                "sales" | "seller" | "reseller" | "dealer" | "wholesale" | "shop" | "store"
            )
        })
}

impl KickAuthor {
    fn include_profile(&mut self, settings: &Settings, chat: i64, user: &User, profile: Chat, emoji: bool) {
        self.aliases.extend(profile.username);
        if let Some(active) = profile.raw["active_usernames"].as_array() {
            self.aliases
                .extend(active.iter().filter_map(|alias| alias.as_str()).map(str::to_owned));
        }
        if !settings.llm_bio_enabled_for(chat) {
            return;
        }
        // Only fixed flags may cross the profile boundary, never the name, alias or channel.
        let commercial = commercial_name(&super::targets::full_name(user))
            || ["first_name", "last_name"]
                .iter()
                .any(|field| profile.raw[*field].as_str().is_some_and(commercial_name));
        for (present, feature) in [
            (commercial, "display_name_commercial"),
            (
                self.aliases.iter().any(|name| commercial_name(name)),
                "username_commercial",
            ),
            (self.aliases.iter().any(|name| !name.is_empty()), "has_username"),
            (user.is_premium, "premium"),
            (emoji, "emoji_status"),
            (profile.personal_chat.is_some(), "personal_channel"),
        ] {
            if present {
                self.account_features.push(feature);
            }
        }
        self.bio = profile.bio.filter(|text| !text.trim().is_empty());
    }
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
    pub(super) async fn collect_removal(
        &self,
        chat: &Chat,
        user: &User,
        at: i64,
        removal: Removal,
        reply: Option<&Message>,
    ) {
        // Telegram's event date is stable on redelivery. A command's actual ban
        // can occur later, which remains the timestamp of its status observation.
        let (kind, status_at) = match removal {
            Removal::Command { requested_at } => ("command", requested_at),
            Removal::ProfileReview => ("profile_review", at),
            Removal::NativeKick => ("native_kick", at),
            Removal::NativeBan => ("native_ban", at),
        };
        let Ok(member) = self.db.get_member(chat.id, user.id).await else {
            tracing::warn!(kind, reason = "member_lookup_failed", "kick teaching skipped");
            return;
        };
        if user.id == self.bot.id || !fresh(at, self.clock.unix_seconds()) || at > status_at {
            tracing::info!(kind, reason = "ineligible_event", "kick teaching skipped");
            return;
        }
        if member.and_then(|m| m.joined_at).is_some_and(|join| join > at) {
            tracing::info!(kind, reason = "newer_join", "kick teaching skipped");
            return;
        }

        // Register before the profile lookup so a concurrent withdrawal covers this job too.
        let teaching = if self.moderation.judge.is_some()
            && kick_history::enabled(&self.settings, chat.id)
            && let Some(scope) = Scope::source(&self.settings, chat.id)
        {
            match self.db.begin_kick_teaching(&scope, chat.id, user.id, at).await {
                Ok(Some(job)) => Some((scope, job)),
                Ok(None) => {
                    tracing::info!(kind, reason = "duplicate_or_superseded", "kick teaching skipped");
                    return;
                }
                Err(_) => {
                    tracing::warn!(kind, reason = "registration_failed", "kick teaching skipped");
                    None
                }
            }
        } else {
            let reason = if kick_history::enabled(&self.settings, chat.id) {
                "judge_unavailable"
            } else {
                "disabled"
            };
            tracing::info!(kind, reason, "kick teaching skipped");
            None
        };

        // A failed profile lookup must not discard message samples. Emoji learning
        // also runs without a judge, independently of the background task limit.
        let mut author = KickAuthor {
            id: user.id,
            aliases: user.username.iter().cloned().collect(),
            bio: None,
            account_features: vec![],
        };
        let (profile_state, profile) = if crate::status::scanning(&self.settings, chat.id).is_some() {
            match timeout(Duration::from_secs(3), self.bot.profile_chat(user.id)).await {
                Err(_) => ("timeout", None),
                Ok(Err(_)) => ("unavailable", None),
                Ok(Ok(p)) if p.id != user.id || p.kind != "private" => ("invalid", None),
                Ok(Ok(_)) if !fresh(at, self.clock.unix_seconds()) => ("stale", None),
                Ok(Ok(p)) => ("available", Some(p)),
            }
        } else {
            ("disabled", None)
        };
        let mut emoji_available = false;
        if let Some(profile) = profile {
            if let Some(emoji) = crate::status::emoji(&profile, user.id, self.clock.unix_seconds()) {
                emoji_available = true;
                if crate::status::record(&self.db, &self.settings, chat.id, user.id, emoji, at, status_at)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        kind,
                        reason = "status_write_failed",
                        "could not record removed member's status"
                    );
                }
            }
            author.include_profile(&self.settings, chat.id, user, profile, emoji_available);
        }
        let Some((scope, job)) = teaching else {
            tracing::info!(
                kind,
                profile = profile_state,
                emoji = emoji_available,
                "kick status checked"
            );
            return;
        };
        let history = &self.moderation.kick_history;
        let mut items = history.recent(chat.id, user.id, at);
        if let Some(reply) = reply
            && reply.chat.id == chat.id
            && reply.from.as_ref().is_some_and(|sender| sender.id == user.id)
            // A stale reply must not erase a newer eligible revision already in the history.
            && !items.iter().any(|item| item.message_id == reply.message_id
                && item.at > reply.edit_date.unwrap_or(reply.date))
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
        let span = tracing::info_span!(
            "kick_teaching",
            job_id = job.id,
            kind,
            candidates = items.len(),
            bio = author.bio.is_some(),
            emoji = emoji_available,
            profile = profile_state
        );
        if items.is_empty() && author.bio.is_none() {
            tracing::info!(parent: &span, reason = "no_inputs", "kick teaching skipped");
            return;
        }
        let remaining = at.saturating_add(JOB_SECONDS).saturating_sub(self.clock.unix_seconds());
        if remaining <= 0 {
            tracing::info!(parent: &span, reason = "expired", "kick teaching skipped");
            return;
        }
        let mut tasks = self.kick_tasks.lock().expect("kick tasks lock poisoned");
        while let Some(result) = tasks.try_join_next() {
            if result.is_err() {
                tracing::warn!("kick teaching task failed");
            }
        }
        if tasks.len() >= MAX_JOBS {
            tracing::warn!(parent: &span, reason = "at_capacity", "kick teaching skipped");
            return;
        }
        let (dispatcher, chat) = (self.clone(), chat.clone());
        tasks.spawn(
            async move {
                tracing::info!("kick teaching started");
                let work = dispatcher.judge_kick_samples(&scope, job, &chat, &author, items);
                if timeout(Duration::from_secs(remaining.min(JOB_SECONDS) as u64), work)
                    .await
                    .is_err()
                {
                    tracing::warn!(reason = "timeout", "kick teaching timed out");
                } else {
                    tracing::info!("kick teaching finished");
                }
            }
            .instrument(span),
        );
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_bio_opt_in_allows_fixed_account_features() {
        let mut settings = Settings::from_pairs([
            ("BOT_TOKEN", "test-token"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("CAP_ADMIN_KEY", "test-key"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222"),
            ("MODERATION_MODE", "confirmed"),
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
            ("LLM_BIO_CHAT_IDS", "-100111"),
        ])
        .unwrap();
        let user = User::from_raw(json!({
            "id":42,"is_bot":false,"is_premium":true,"first_name":"Alice","last_name":"代開會員"
        }));
        let profile = Chat::from_raw(json!({
            "id":42,"type":"private","username":"alice","active_usernames":["example_shop"],
            "bio":"Example bio","personal_chat":{"id":-100111,"type":"channel","username":"example_channel"}
        }));
        let collect = |settings: &Settings, chat| {
            let mut author = KickAuthor {
                id: user.id,
                aliases: vec![],
                bio: None,
                account_features: vec![],
            };
            author.include_profile(settings, chat, &user, profile.clone(), true);
            author
        };
        let allowed = collect(&settings, -100111);
        assert_eq!(
            allowed.account_features,
            [
                "display_name_commercial",
                "username_commercial",
                "has_username",
                "premium",
                "emoji_status",
                "personal_channel"
            ]
        );
        assert_eq!(allowed.bio.as_deref(), Some("Example bio"));
        assert!(!commercial_name("workshopper"));
        assert!(!commercial_name("Alice"));
        let unlisted = collect(&settings, -100222);
        assert!(unlisted.account_features.is_empty() && unlisted.bio.is_none());
        assert_eq!(unlisted.aliases, ["alice", "example_shop"]);
        settings.account_scan = false;
        let disabled = collect(&settings, -100111);
        assert!(disabled.account_features.is_empty() && disabled.bio.is_none());
    }
}
