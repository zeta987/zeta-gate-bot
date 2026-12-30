//! Permanent member bans initiated in the private review group.

use std::time::Duration;

use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{CentralKick, Dispatcher, HandlerResult, ModerationMode, central_fresh, targets, texts};
use crate::bot::dispatch::is_group;
use crate::bot::probe::{ordinary_probe_member, private_admin_chat};
use crate::bot::unban::{forwarded, owner_command_actor};
use crate::db::moderation::Case;
use crate::tg::Bot;
use crate::tg::types::{ChatMember, Message};

fn direct_target(args: &str) -> Option<(Option<i64>, i64)> {
    let mut words = args.split_whitespace();
    let first = targets::numeric_id(words.next()?)?;
    match (first, words.next(), words.next()) {
        (user, None, None) if user > 0 => Some((None, user)),
        (source, Some(id), None) if source < 0 => Some((Some(source), targets::numeric_id(id).filter(|&u| u > 0)?)),
        _ => None,
    }
}

fn has_target_entity(message: &Message) -> bool {
    // The ordinary target resolver reads raw entities, including text mentions
    // with missing offsets. A numeric command must not have a second identity.
    message.raw["entities"].as_array().is_some_and(|entities| {
        entities.iter().any(|entity| {
            matches!(
                entity["type"].as_str(),
                Some("text_mention" | "mention" | "text_link" | "url")
            )
        })
    })
}

fn unique_source(choices: &[(i64, String)], incomplete: bool) -> Option<i64> {
    match choices {
        [(source, _)] if !incomplete => Some(*source),
        _ => None,
    }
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
    // Even a managed review group must never resolve a bare user ID locally.
    // A second argument may identify a cross-group target.
    let mut words = args.split_whitespace();
    let Some(word) = words.next() else { return false };
    if words.next().is_some() {
        return false;
    }
    // Only explicit channel IDs or named mentions use the local resolver.
    // It inspects entities before parsing IDs, including on malformed tokens.
    targets::numeric_id(word).is_some_and(|id| id < 0 && id.to_string() == word)
        || word
            .strip_prefix('@')
            .is_some_and(|name| name.starts_with(|c: char| c.is_ascii_alphabetic()))
        || word.starts_with(char::is_alphabetic)
            && matches!(targets::first_mention(message), Some(targets::Mention::User(_)))
}

enum Location {
    Member(i64, String),
    Absent,
    Incomplete,
}

// Missing or malformed flags default to false on the typed ChatMember.
// Only an explicit denial can eliminate a group from the search.
fn restriction_rights(member: &ChatMember) -> Option<bool> {
    match member.status.as_str() {
        "member" | "left" | "kicked" | "restricted" => Some(false),
        "administrator" => member.raw["can_restrict_members"].as_bool(),
        "creator" if member.user.raw["is_bot"] == false => Some(true),
        _ => None,
    }
}

// Use the one-shot reads. In particular, a failed lookup must never be
// interpreted as proof that a second matching group does not exist.
async fn locate_member(bot: &Bot, source: i64, actor: i64, user: i64) -> Location {
    let Ok((me, _)) = bot.probe_kick_member(source, bot.id).await else {
        return Location::Incomplete;
    };
    if me.user.id != bot.id || me.user.raw["is_bot"] != true {
        return Location::Incomplete;
    }
    match restriction_rights(&me) {
        Some(false) => return Location::Absent,
        Some(true) => {}
        None => return Location::Incomplete,
    }
    let actor_rights = match bot.probe_kick_member(source, actor).await {
        Ok((admin, _)) if admin.user.id == actor && admin.user.raw["is_bot"] == false => restriction_rights(&admin),
        _ => None,
    };
    if actor_rights == Some(false) {
        return Location::Absent;
    }
    // Even when the actor lookup failed, the verified bot administrator
    // can still establish that the target is absent.
    let Ok((target, _)) = bot.probe_kick_member(source, user).await else {
        return Location::Incomplete;
    };
    if target.user.id != user || target.user.raw["is_bot"] != false {
        return Location::Incomplete;
    }
    if matches!(target.status.as_str(), "left" | "kicked")
        || target.status == "restricted" && target.raw["is_member"] == false
    {
        return Location::Absent;
    }
    if actor_rights != Some(true) || !ordinary_probe_member(&target, user) {
        return Location::Incomplete;
    }
    let Ok(chat) = bot.profile_chat(source).await else {
        return Location::Incomplete;
    };
    if chat.id != source || chat.kind != "supergroup" {
        return Location::Incomplete;
    }
    Location::Member(source, chat.title.unwrap_or_default())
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
    fn central_source(&self, chat: i64) -> bool {
        chat < 0
            && self.settings.admin_chat_id != Some(chat)
            && self.settings.allowed_chat_ids.contains(&chat)
            && !self.settings.is_profile_attribution_test_chat(chat)
            && self.settings.moderation_mode_for(chat) != ModerationMode::Off
    }

    async fn central_sources(&self, actor: i64, user: i64) -> (Vec<(i64, String)>, bool) {
        let mut choices = Vec::new();
        let mut incomplete = false;
        let mut sources = self
            .settings
            .allowed_chat_ids
            .iter()
            .copied()
            .filter(|&chat| self.central_source(chat));
        let scan = async {
            let mut pending = JoinSet::new();
            loop {
                while pending.len() < 4
                    && let Some(source) = sources.next()
                {
                    let bot = self.bot.clone();
                    pending.spawn(async move {
                        timeout(Duration::from_secs(4), locate_member(&bot, source, actor, user))
                            .await
                            .unwrap_or(Location::Incomplete)
                    });
                }
                match pending.join_next().await {
                    Some(Ok(Location::Member(id, title))) => choices.push((id, title)),
                    Some(Ok(Location::Absent)) => {}
                    Some(Ok(Location::Incomplete) | Err(_)) => incomplete = true,
                    None => break,
                }
            }
        };
        // Dropping the set cancels outstanding reads. Keep completed options,
        // but an unfinished search cannot authorize any automatic action.
        if timeout(Duration::from_secs(8), scan).await.is_err() {
            incomplete = true;
        }
        choices.sort_unstable_by_key(|(chat, _)| *chat);
        (choices, incomplete)
    }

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
        if !args.is_empty() && has_target_entity(message) {
            return Ok(());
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
        } else if let Some((explicit_source, user)) = direct_target(args) {
            if user == actor || user == self.bot.id {
                self.send_to_message(message, texts::CENTRAL_KICK_DENIED, None, true)
                    .await?;
                return Ok(());
            }
            if !self
                .db
                .claim_central_kick(message.chat.id, message.message_id, self.clock.unix_seconds())
                .await?
            {
                return Ok(());
            }
            let source = if let Some(source) = explicit_source {
                source
            } else {
                let (choices, incomplete) = self.central_sources(actor, user).await;
                let Some(source) = unique_source(&choices, incomplete) else {
                    if self.is_review_owner(actor, true).await {
                        for text in texts::central_kick_choices(user, &choices, incomplete) {
                            self.send_to_message(message, &text, None, true).await?;
                        }
                    }
                    return Ok(());
                };
                source
            };
            let _guard = self.verifier.user_lock(source, user).await;
            // Other groups can change while waiting for this member's lock.
            // A newly unique but different group is not the original target.
            let still_unique = async {
                if explicit_source.is_some() {
                    return true;
                }
                let (choices, incomplete) = self.central_sources(actor, user).await;
                unique_source(&choices, incomplete) == Some(source)
            };
            match self
                .central_kick_locked(message, actor, source, user, None, still_unique)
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
        case: Option<&Case>,
        guard: impl std::future::Future<Output = bool>,
    ) -> CentralKick {
        if self.settings.admin_chat_id != Some(message.chat.id)
            || !self.central_source(source)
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
        let result = if case.is_some_and(Case::is_feedback_review) {
            // The caller records this local confirmation from the bound revision.
            // It does not authorize a separate kick-teaching request.
            self.ban_member_and_freeze(source, &member.user, Some(actor), false)
                .await
        } else {
            self.ban_and_collect_removal(&chat, &member.user, actor, &member.user, message.date, None)
                .await
        };
        match result {
            Ok(false) => return CentralKick::Uncertain,
            Err(error) => {
                // ban_member only writes the record after Telegram confirms success.
                tracing::warn!(source, user, %error, "central kick accepted but ban record failed");
            }
            Ok(true) => {}
        }
        if message.raw["reply_to_message"].is_null() {
            self.sync_kicked_sweeps(source, user).await;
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
    use crate::tg::testing::FakeTelegram;

    #[tokio::test]
    async fn only_verified_denial_of_bot_rights_excludes_a_group_without_further_lookups() {
        let me = json!({"id":42,"is_bot":true});
        for (response, excluded) in [
            (json!({"user":me,"status":"member"}), true),
            (json!({"user":me,"status":"restricted"}), true),
            (json!({"user":me,"status":"left"}), true),
            (json!({"user":me,"status":"kicked"}), true),
            (
                json!({"user":me,"status":"administrator","can_restrict_members":false}),
                true,
            ),
            (json!({"user":me,"status":"administrator"}), false),
            (
                json!({"user":me,"status":"administrator","can_restrict_members":"false"}),
                false,
            ),
            (json!({"user":me,"status":"creator"}), false),
            (json!({"user":me,"status":"unexpected"}), false),
            (json!({"user":me}), false),
            (json!({"user":{"id":42,"is_bot":false},"status":"member"}), false),
            (json!({"user":{"id":42},"status":"member"}), false),
            (json!({"user":{"id":43,"is_bot":true},"status":"left"}), false),
        ] {
            let api = std::sync::Arc::new(FakeTelegram::default());
            let bot = Bot::new(api.clone(), 42, "fixture_bot");
            api.push_result("getChatMember", Ok(response));
            let result = locate_member(&bot, -100111, 7, 43).await;
            if excluded {
                assert!(matches!(result, Location::Absent));
            } else {
                assert!(matches!(result, Location::Incomplete));
            }
            assert_eq!(
                api.calls(),
                [("getChatMember".to_owned(), json!({"chat_id":-100111, "user_id":42}))]
            );
        }
        let api = std::sync::Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 42, "fixture_bot");
        api.push_result("getChatMember", Err(crate::tg::TgError::new(429, "busy")));
        assert!(matches!(
            locate_member(&bot, -100111, 7, 43).await,
            Location::Incomplete
        ));
        assert_eq!(api.calls().len(), 1);
    }

    #[tokio::test]
    async fn confirmed_actor_denial_skips_the_target_and_chat_lookups() {
        for status in ["member", "restricted", "left", "kicked", "administrator"] {
            let api = std::sync::Arc::new(FakeTelegram::default());
            let bot = Bot::new(api.clone(), 42, "fixture_bot");
            api.push_result(
                "getChatMember",
                Ok(json!({"user":{"id":42,"is_bot":true},"status":"administrator","can_restrict_members":true})),
            );
            api.push_result(
                "getChatMember",
                Ok(json!({"user":{"id":7,"is_bot":false},"status":status,"can_restrict_members":false})),
            );
            assert!(matches!(locate_member(&bot, -100111, 7, 43).await, Location::Absent));
            assert_eq!(
                api.calls(),
                [42, 7].map(|id| ("getChatMember".to_owned(), json!({"chat_id":-100111,"user_id":id})))
            );
        }
    }

    #[tokio::test]
    async fn unknown_actor_rights_require_verified_target_absence_to_exclude_a_group() {
        let actor = json!({"id":7,"is_bot":false});
        for response in [
            Err(crate::tg::TgError::new(503, "unavailable")),
            Ok(json!({"user":actor,"status":"administrator"})),
            Ok(json!({"user":actor,"status":"administrator","can_restrict_members":0})),
            Ok(json!({"user":actor,"status":"unexpected"})),
            Ok(json!({"user":{"id":7},"status":"member"})),
            Ok(json!({"user":{"id":7,"is_bot":true},"status":"left"})),
            Ok(json!({"user":{"id":8,"is_bot":false},"status":"member"})),
        ] {
            for status in ["member", "left"] {
                let api = std::sync::Arc::new(FakeTelegram::default());
                let bot = Bot::new(api.clone(), 42, "fixture_bot");
                api.push_result(
                    "getChatMember",
                    Ok(json!({"user":{"id":42,"is_bot":true},"status":"administrator","can_restrict_members":true})),
                );
                api.push_result("getChatMember", response.clone());
                api.push_result(
                    "getChatMember",
                    Ok(json!({"user":{"id":43,"is_bot":false},"status":status})),
                );
                let result = locate_member(&bot, -100111, 7, 43).await;
                if status == "left" {
                    assert!(matches!(result, Location::Absent));
                } else {
                    assert!(matches!(result, Location::Incomplete));
                }
                assert_eq!(
                    api.calls(),
                    [42, 7, 43].map(|id| ("getChatMember".to_owned(), json!({"chat_id":-100111,"user_id":id})))
                );
            }
        }
    }

    #[tokio::test]
    async fn authorized_lookup_requires_an_ordinary_target_or_verified_absence() {
        for (status, is_member) in [
            ("member", None),
            ("left", None),
            ("kicked", None),
            ("restricted", Some(true)),
            ("restricted", Some(false)),
            ("restricted", None),
            ("administrator", None),
            ("creator", None),
            ("unknown", None),
        ] {
            let api = std::sync::Arc::new(FakeTelegram::default());
            let bot = Bot::new(api.clone(), 42, "fixture_bot");
            api.push_result(
                "getChat",
                Ok(json!({"id":-100111,"type":"supergroup","title":"Example Group"})),
            );
            for response in [
                json!({"user":{"id":42,"is_bot":true},"status":"administrator","can_restrict_members":true}),
                json!({"user":{"id":7,"is_bot":false},"status":"creator"}),
                json!({"user":{"id":43,"is_bot":false},"status":status,"is_member":is_member}),
            ] {
                api.push_result("getChatMember", Ok(response));
            }
            let result = locate_member(&bot, -100111, 7, 43).await;
            match (status, is_member) {
                ("member", _) | ("restricted", Some(true)) => {
                    assert!(matches!(result, Location::Member(-100111, title) if title == "Example Group"));
                    assert_eq!(api.calls().len(), 4);
                }
                ("left" | "kicked", _) | ("restricted", Some(false)) => {
                    assert!(matches!(result, Location::Absent));
                    assert_eq!(api.calls().len(), 3);
                }
                _ => {
                    assert!(matches!(result, Location::Incomplete));
                    assert_eq!(api.calls().len(), 3);
                }
            }
        }
    }

    #[test]
    fn only_the_same_complete_unique_match_survives_a_second_lookup() {
        let original = (-100111, "Original".to_owned());
        let other = (-100222, "Other".to_owned());
        let selected = unique_source(std::slice::from_ref(&original), false);
        assert_eq!(selected, Some(original.0));
        assert_ne!(unique_source(&[], false), selected);
        assert_ne!(unique_source(std::slice::from_ref(&original), true), selected);
        assert_ne!(unique_source(std::slice::from_ref(&other), false), selected);
        assert_ne!(unique_source(&[original, other], false), selected);
    }

    #[test]
    fn numeric_commands_reject_target_entities_without_rejecting_bot_command_metadata() {
        for args in ["43", "-100111 43"] {
            let raw = json!({
                "text":format!("/kick@fixture_bot {args}"),
                "entities":[{"type":"bot_command","offset":0,"length":17}]
            });
            let original = Message::from_raw(raw.clone());
            assert_eq!(targets::command(&original, "fixture_bot"), Some(("kick", args)));
            assert!(!has_target_entity(&original));
            assert!(!local_target(&original, args, 42));
            for entity in [
                json!({"type":"text_mention","user":{"id":44,"is_bot":false},"offset":18+args.len()-2,"length":2}),
                json!({"type":"text_mention","user":{"id":44}}),
                json!({"type":"mention","offset":18,"length":2}),
                json!({"type":"text_link","url":"tg://user?id=44","offset":18,"length":2}),
            ] {
                let mut altered = raw.clone();
                altered["entities"].as_array_mut().unwrap().push(entity);
                let altered = Message::from_raw(altered);
                assert!(has_target_entity(&altered));
                assert!(!local_target(&altered, args, 42));
            }
        }
    }

    #[test]
    fn managed_review_groups_keep_local_targets_separate_from_cross_group_commands() {
        let mut raw = json!({"chat": {"id": -100111}});
        let message = Message::from_raw(raw.clone());
        assert!(!local_target(&message, "43", 42));
        assert!(!local_target(&message, "  0043  ", 42));
        assert!(!local_target(&message, "9223372036854775808", 42));
        for malformed in [
            "+43",
            "＋43",
            "４３",
            "4.3",
            "4_3",
            "4e3",
            "-043",
            "--43",
            "\u{200b}43",
            "@43",
        ] {
            assert!(!local_target(&message, malformed, 42), "{malformed}");
            assert_eq!(direct_target(malformed), None, "{malformed}");
        }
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
    fn direct_targets_require_a_positive_user_and_optional_negative_group() {
        assert_eq!(direct_target("-100111 42"), Some((Some(-100111), 42)));
        assert_eq!(direct_target("  43  "), Some((None, 43)));
        for invalid in [
            "",
            "0",
            "+42",
            "9223372036854775808",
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
