//! Permanent member bans initiated in the private review group.

use super::{CentralKick, Dispatcher, HandlerResult, ModerationMode, central_fresh, targets, texts};
use crate::bot::dispatch::is_group;
use crate::bot::probe::{ordinary_probe_member, private_admin_chat};
use crate::bot::unban::{forwarded, owner_command_actor};
use crate::tg::types::Message;

fn direct_target(args: &str) -> Option<(i64, i64)> {
    let mut words = args.split_whitespace();
    let source = targets::numeric_id(words.next()?)?;
    let user = targets::numeric_id(words.next()?)?;
    (source < 0 && user > 0 && words.next().is_none()).then_some((source, user))
}

fn local_target(message: &Message, args: &str, bot_id: i64) -> bool {
    if !message.raw["external_reply"].is_null() || !message.raw["reply_to_story"].is_null() {
        return false;
    }
    if !message.raw["reply_to_message"].is_null() || !message.raw["quote"].is_null() {
        return args.is_empty()
            && targets::explicit_reply(message).is_some_and(|reply| {
                reply.chat.id == message.chat.id
                    && reply.message_id > 0
                    && !forwarded(reply)
                    && reply.from.as_ref().is_none_or(|user| user.id != bot_id)
                    && (reply.sender_chat.is_some() || reply.from.as_ref().is_some_and(|user| !user.is_bot))
            });
    }
    // A second argument may identify a cross-group target. Never let the local
    // resolver interpret its first token as a sender-channel ban.
    let mut words = args.split_whitespace();
    words.next().is_some() && words.next().is_none()
}

fn original_card(message: &Message, bot_id: i64) -> bool {
    targets::explicit_reply(message).is_some_and(|card| {
        card.message_id > 0
            && card.message_id != message.message_id
            && card.date > 0
            && card.chat.id == message.chat.id
            && is_group(&card.chat)
            && card.from.as_ref().is_some_and(|u| u.id == bot_id && u.is_bot)
            && !forwarded(card)
            && [
                "sender_chat",
                "via_bot",
                "sender_business_bot",
                "business_connection_id",
                "external_reply",
            ]
            .iter()
            .all(|key| card.raw[*key].is_null())
    })
}

impl Dispatcher {
    pub(in crate::bot) async fn cmd_central_kick(&self, message: &Message, args: &str) -> HandlerResult {
        if forwarded(message) || !message.raw["edit_date"].is_null() {
            return Ok(());
        }
        if self.settings.chat_allowed(message.chat.id)
            && local_target(message, args, self.bot.id)
            && !targets::numeric_id(args.trim())
                .is_some_and(|id| id < 0 && self.settings.allowed_chat_ids.contains(&id))
        {
            return self.cmd_kick(message, args).await;
        }
        let Some(actor) = owner_command_actor(message) else {
            return Ok(());
        };
        if !is_group(&message.chat)
            || !private_admin_chat(&message.chat)
            || message.message_id <= 0
            || !central_fresh(message, self.clock.unix_seconds())
            || message.text.is_none()
            || message.caption.is_some()
            || !message.raw["rich_message"].is_null()
            || !message.raw["external_reply"].is_null()
            || !message.raw["reply_to_story"].is_null()
            || !self.command_allowed(message)
        {
            return Ok(());
        }
        let response = if !self.is_review_owner(actor, true).await {
            texts::CENTRAL_KICK_DENIED.to_owned()
        } else if !message.raw["reply_to_message"].is_null() || !message.raw["quote"].is_null() {
            // Never reinterpret a malformed, foreign or inaccessible reply as a pair of IDs.
            if original_card(message, self.bot.id) {
                return if args.is_empty() {
                    self.cmd_case_kick(message, actor).await
                } else {
                    self.cmd_sweep_kick(message, args, actor).await
                };
            }
            texts::CENTRAL_KICK_USAGE.to_owned()
        } else if let Some((source, user)) = direct_target(args) {
            if !self
                .db
                .claim_central_kick(message.chat.id, message.message_id, self.clock.unix_seconds())
                .await?
            {
                return Ok(());
            }
            let _guard = self.verifier.user_lock(source, user).await;
            match self
                .central_kick_locked(message, actor, source, user, std::future::ready(true))
                .await
            {
                CentralKick::Banned(deleted) => texts::central_kick_result(source, user, Some(deleted)),
                CentralKick::Uncertain => texts::central_kick_result(source, user, None),
                CentralKick::Rejected => texts::CENTRAL_KICK_DENIED.to_owned(),
            }
        } else {
            texts::CENTRAL_KICK_USAGE.to_owned()
        };
        self.send_to_message(message, &response, None, true).await?;
        Ok(())
    }

    /// The caller has claimed this command and holds the source member's lock.
    pub(in crate::bot) async fn central_kick_locked(
        &self,
        message: &Message,
        actor: i64,
        source: i64,
        user: i64,
        guard: impl std::future::Future<Output = bool>,
    ) -> CentralKick {
        if self.settings.admin_chat_id != Some(message.chat.id)
            || source >= 0
            || source == message.chat.id
            || !self.settings.allowed_chat_ids.contains(&source)
            || self.settings.is_profile_attribution_test_chat(source)
            || self.settings.moderation_mode_for(source) == ModerationMode::Off
            || user <= 0
            || user == actor
            || user == self.bot.id
            || !central_fresh(message, self.clock.unix_seconds())
            || !self.is_review_owner(actor, true).await
        {
            return CentralKick::Rejected;
        }
        // This also checks the bot's current restriction rights and identity.
        let Some(chat) = self.owner_unban_target(source).await else {
            return CentralKick::Rejected;
        };
        if chat.kind != "supergroup" || !self.has_current_moderation_rights(source, actor).await {
            return CentralKick::Rejected;
        }
        let Ok(member) = self.bot.get_chat_member(source, user).await else {
            return CentralKick::Rejected;
        };
        // A card can expire or be superseded while the live lookups are in flight.
        if !ordinary_probe_member(&member, user) || !guard.await || !central_fresh(message, self.clock.unix_seconds()) {
            return CentralKick::Rejected;
        }

        // Neither the review command nor its reply identifies a source message.
        // Only a bound moderation case can confirm a particular revision.
        match self
            .ban_and_collect_removal(&chat, &member.user, actor, &member.user, message.date, None)
            .await
        {
            Ok(false) => return CentralKick::Uncertain,
            Err(error) => {
                // ban_member only writes the record after Telegram confirms success.
                tracing::warn!(source, user, %error, "central kick accepted but ban record failed");
            }
            Ok(true) => {}
        }
        let deleted = self
            .purge_banned_member(source, user, None)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(source, user, %error, "central kick accepted but cleanup failed");
                0
            });
        CentralKick::Banned(deleted)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn managed_review_groups_keep_local_targets_separate_from_cross_group_commands() {
        let mut raw = json!({"chat": {"id": -100111}});
        let message = Message::from_raw(raw.clone());
        assert!(local_target(&message, "43", 42));
        assert!(local_target(&message, "@alice", 42));
        assert!(local_target(&message, "-100555", 42));
        assert!(!local_target(&message, "-100222 43", 42));
        assert!(!local_target(&message, "-100222 unknown", 42));
        raw["reply_to_message"] = json!({"chat":{"id":-100111},"message_id":10,"from":{"id":43,"is_bot":false}});
        assert!(local_target(&Message::from_raw(raw.clone()), "", 42));
        raw["reply_to_message"]["from"] = json!({"id":42,"is_bot":true});
        let reply = Message::from_raw(raw);
        assert!(!local_target(&reply, "", 42));
        assert!(!local_target(&reply, "1", 42));
        assert!(!local_target(&reply, "-100222 43", 42));
    }

    #[test]
    fn direct_targets_require_one_group_and_one_positive_user() {
        assert_eq!(direct_target("-100111 42"), Some((-100111, 42)));
        for invalid in [
            "",
            "-100111",
            "1 2",
            "-100111 0",
            "-100111 -42",
            "-100111 +42",
            "-100111 @alice",
            "-100111 42 43",
            "-100111 9223372036854775808",
        ] {
            assert_eq!(direct_target(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn only_original_accessible_bot_cards_in_the_same_group_can_be_selected() {
        let card = json!({
            "message_id": 10, "date": 90, "chat": {"id": -100111, "type": "supergroup"},
            "from": {"id": 42, "is_bot": true}
        });
        let valid = |card| {
            let request = Message::from_raw(json!({
                "message_id": 11, "chat": {"id": -100111, "type": "supergroup"}, "reply_to_message": card
            }));
            original_card(&request, 42)
        };
        assert!(valid(card.clone()));
        for (field, value) in [
            ("message_id", json!(0)),
            ("message_id", json!(11)),
            ("date", json!(0)),
            ("chat", json!({"id": -100222, "type": "supergroup"})),
            ("from", json!({"id": 42})),
            ("from", json!({"id": 43, "is_bot": true})),
            ("via_bot", json!({"id": 42})),
            ("forward_origin", json!({"type":"user"})),
            ("forward_date", json!(80)),
            ("external_reply", json!({})),
            ("is_automatic_forward", json!(true)),
        ] {
            let mut altered = card.clone();
            altered[field] = value;
            assert!(!valid(altered), "{field}");
        }
    }
}
