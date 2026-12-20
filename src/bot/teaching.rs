//! Explicit examples selected by the current owner inside the private review group.

use std::time::Duration;

use tokio::time::timeout;

use super::dispatch::{Dispatcher, HandlerResult, is_group};
use super::probe::private_admin_chat;
use super::unban::owner_command_actor;
use super::{targets, texts};
use crate::config::{LlmMode, LlmProvider};
use crate::db::DbError;
use crate::judge::{self, JudgeInput, JudgeOutcome};
use crate::model::Authored;
use crate::status;
use crate::teaching::{self, Mode, Scope};
use crate::tg::extract::{head_authored, utf16_slice};
use crate::tg::media::MediaRef;
use crate::tg::types::Message;

enum Action {
    Help,
    List(usize),
    Remove(i64),
    Add,
}

fn action(message: &Message, args: &str) -> Option<Action> {
    let mut words = args.split_whitespace();
    let verb = words.next().unwrap_or_default();
    if ["list", "remove", "help"].iter().any(|s| verb.eq_ignore_ascii_case(s)) {
        let sample = head_authored(&message.raw);
        if sample.has_media || sample.has_rich_message {
            return None;
        }
        let arg = words.next();
        if words.next().is_some() || arg.is_some_and(|s| !s.bytes().all(|c| c.is_ascii_digit())) {
            return None;
        }
        return match verb.to_ascii_lowercase().as_str() {
            "list" => Some(Action::List(arg.unwrap_or("1").parse().ok().filter(|&page| page > 0)?)),
            "remove" => Some(Action::Remove(arg?.parse().ok().filter(|&id| id > 0)?)),
            "help" if arg.is_none() => Some(Action::Help),
            _ => None,
        };
    }
    if args.is_empty()
        && message.caption.is_none()
        && message.raw["reply_to_message"].is_null()
        && message.raw["external_reply"].is_null()
        && !head_authored(&message.raw).has_media
    {
        return Some(Action::Help);
    }
    Some(Action::Add)
}

fn selected_sample(message: &Message, args: &str) -> Option<(Authored, Option<MediaRef>)> {
    // An explicit body or attachment always wins over the reply. In particular,
    // never fall back to a reply when the selected attachment is unsupported.
    let own = !args.is_empty() || message.caption.is_some() || head_authored(&message.raw).has_media;
    let source = if own {
        message
    } else {
        targets::explicit_reply(message)?
    };
    if source.chat.id != message.chat.id
        || !is_group(&source.chat)
        || source.message_id <= 0
        || (!own && source.message_id == message.message_id)
        || source.is_service()
        || source
            .raw
            .get("has_protected_content")
            .is_some_and(|v| v.as_bool() != Some(false))
        || !source.raw["message"].is_null()
        || !source.raw["edited_message"].is_null()
        || !source.raw["rich_message"].is_null()
        || (source.text.is_some() && source.caption.is_some())
    {
        return None;
    }
    let mut sample = head_authored(&source.raw);
    if own {
        let removed = sample.text.strip_suffix(args)?.encode_utf16().count();
        sample.text = args.to_owned();
        sample.entities.retain_mut(|entity| {
            entity.length = entity.length.saturating_sub(removed.saturating_sub(entity.offset));
            entity.offset = entity.offset.saturating_sub(removed);
            entity.length != 0
        });
    }
    if sample.text.encode_utf16().count() > 4096
        || sample.entities.len() > 100
        || sample
            .entities
            .iter()
            .any(|e| e.length == 0 || utf16_slice(&sample.text, e.offset, e.length).is_none())
    {
        return None;
    }
    let file = if sample.has_media {
        Some(MediaRef::from_message(&source.raw)?)
    } else {
        if sample.text.trim().is_empty() {
            return None;
        }
        None
    };
    // Keep only the selected content. Forwarding, quote, reply, sender, and
    // inline-bot metadata have no place in a sample or its assessment.
    let authored = Authored {
        text: sample.text,
        entities: sample.entities,
        button_urls: sample.button_urls,
        has_media: file.is_some(),
        ..Authored::default()
    };
    Some((authored, file))
}

impl Dispatcher {
    pub(super) async fn cmd_teaching(&self, message: &Message, name: &str, args: &str) -> HandlerResult {
        let Some(actor) = owner_command_actor(message) else {
            return Ok(());
        };
        if !is_group(&message.chat) || !private_admin_chat(&message.chat) || message.message_id <= 0 {
            return Ok(());
        }
        let requested = action(message, args);
        // An owner must be able to withdraw a mistake while a different sample
        // is awaiting Gemini, including after the regular command quota is used.
        let allowed = if matches!(requested, Some(Action::Remove(_))) {
            self.teaching_removals
                .lock()
                .expect("teaching throttle poisoned")
                .allow(message)
        } else {
            self.command_allowed(message)
        };
        if !allowed {
            self.send_to_message(message, texts::TEACHING_BUSY, None, true).await?;
            return Ok(());
        }
        let guard = if matches!(requested, Some(Action::Add)) {
            Some(self.verifier.user_lock(message.chat.id, actor).await)
        } else {
            None
        };
        let response = if !self.is_review_owner(actor, true).await {
            texts::TEACHING_DENIED.to_owned()
        } else if let Some(scope) = Scope::configured(&self.settings) {
            if name == "teachstatus"
                && message.caption.is_none()
                && let Some(Action::List(page)) = requested
            {
                return self.send_status_list(&scope, actor, message, page).await;
            }
            match self
                .teaching_action(&scope, name, actor, message, args, requested)
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    tracing::warn!(%error, "could not process teaching command");
                    texts::TEACHING_FAILED.to_owned()
                }
            }
        } else {
            texts::TEACHING_SCOPE.to_owned()
        };
        drop(guard);
        self.send_to_message(message, &response, None, true).await?;
        Ok(())
    }

    async fn teaching_action(
        &self,
        scope: &Scope,
        name: &str,
        actor: i64,
        message: &Message,
        args: &str,
        requested: Option<Action>,
    ) -> Result<String, DbError> {
        if name == "teachstatus" {
            return self.status_action(scope, actor, message, args, requested).await;
        }
        let both = name == "teachall";
        let mode = if name == "blacklist" {
            Mode::Blacklist
        } else {
            Mode::Teach
        };
        match requested {
            None | Some(Action::Help) if both => return Ok(texts::TEACH_ALL_HELP.to_owned()),
            None => return Ok(texts::TEACHING_INVALID.to_owned()),
            Some(Action::Help) => return Ok(texts::teaching_help(mode)),
            Some(Action::List(page)) if both => {
                let (total, items) = self.db.teaching_list(scope, page).await?;
                return Ok(texts::teaching_pair_list(scope.admin, total, &items, page));
            }
            Some(Action::List(page)) => {
                let samples = self.db.teaching_samples(scope).await?;
                return Ok(texts::teaching_list(
                    mode,
                    scope,
                    &samples,
                    page,
                    self.clock.unix_seconds(),
                ));
            }
            Some(Action::Remove(id)) => {
                let change = self.db.teaching_change().await;
                if self.db.seen_teaching_command(scope.admin, message.message_id).await? {
                    return Ok(texts::TEACHING_REPLAY.to_owned());
                }
                if !self.is_review_owner(actor, true).await {
                    return Ok(texts::TEACHING_DENIED.to_owned());
                }
                if both {
                    let removed = change.remove_teaching_pair(scope, id, message.message_id).await?;
                    return Ok(texts::teaching_pair_removed(id, removed));
                }
                let removed = change.remove_teaching(scope, mode, id, message.message_id).await?;
                return Ok(texts::teaching_removed(mode, id, removed));
            }
            Some(Action::Add) => {}
        }
        if self.db.seen_teaching_command(scope.admin, message.message_id).await? {
            return Ok(texts::TEACHING_REPLAY.to_owned());
        }
        if args.is_empty() && message.caption.is_none() && !message.raw["quote"].is_null() {
            return Ok(texts::TEACHING_QUOTE.to_owned());
        }
        let Some((authored, file)) = selected_sample(message, args) else {
            return Ok(texts::TEACHING_INVALID.to_owned());
        };
        // A withdrawal during getFile must also supersede this request. Keep
        // the immutable snapshot, never a read lock, across the download.
        let before = self.db.teaching_samples(scope).await?;
        let key = self.db.teaching_key(scope, self.clock.unix_seconds()).await?;
        let bytes = if let Some(media) = &file {
            let Ok(Ok(bytes)) = timeout(Duration::from_secs(4), media.download(&self.bot)).await else {
                return Ok(texts::TEACHING_MEDIA_ERROR.to_owned());
            };
            Some(bytes)
        } else {
            None
        };
        // Hash the whole selected sample off the runtime thread. Move the original
        // buffer back for a possible assessment instead of copying the attachment.
        let prepared = tokio::task::spawn_blocking(move || {
            let signature = teaching::Signature::build(&key, &authored, file.as_ref(), bytes.as_deref())?;
            let find = |mode| {
                before
                    .iter()
                    .find(|row| row.mode == mode && row.signature.same_material(&signature))
            };
            let blacklist = find(Mode::Blacklist).map(|row| row.id);
            let teach = find(Mode::Teach);
            let score = teach
                .filter(|row| row.command_id > 0)
                .and_then(|row| row.score)
                .filter(|score| (0.0..=1.0).contains(score));
            let state = (blacklist, teach.map(|row| row.id), score);
            Some((signature, authored, file, bytes, state))
        })
        .await;
        let Ok(Some((signature, authored, file, bytes, (blacklist_before, teach_before, manual_score)))) = prepared
        else {
            return Ok(texts::TEACHING_INVALID.to_owned());
        };
        let identity = signature.identity();
        let prior = manual_score.filter(|_| mode == Mode::Teach);
        let score = if let Some(score) = prior {
            Some(score)
        } else if mode == Mode::Teach
            && self.settings.llm_mode != LlmMode::Off
            && self.settings.llm_provider == LlmProvider::Gemini
            && let Some(judge) = &self.moderation.judge
        {
            if file.is_some() && !self.is_review_owner(actor, true).await {
                return Ok(texts::TEACHING_DENIED.to_owned());
            }
            let input = JudgeInput {
                destinations: teaching::decision_destinations(&authored),
                text: authored.text,
                ..JudgeInput::default()
            };
            let media = file.as_ref().map(MediaRef::mime_type).zip(bytes.as_deref());
            let deadline = judge::call_timeout(&self.settings) + Duration::from_millis(250);
            match timeout(deadline, judge.assess_teaching(&input, media)).await {
                Ok(JudgeOutcome::Verdict { provider, p_spam })
                    if provider == judge::gemini::NAME && (0.0..=1.0).contains(&p_spam) =>
                {
                    Some(p_spam)
                }
                _ => None,
            }
        } else {
            None
        };
        drop(bytes);
        let change = self.db.teaching_change().await;
        if !self.is_review_owner(actor, true).await {
            return Ok(texts::TEACHING_DENIED.to_owned());
        }
        // Either use may have been withdrawn or replaced while Gemini was busy.
        // Consume this command too, so redelivery cannot undo the withdrawal.
        let (blacklist_now, teach_now, current_score) = self.db.manual_teaching_state(scope, &identity).await?;
        if blacklist_before.is_some() && blacklist_before != blacklist_now
            || teach_before.is_some() && teach_before != teach_now
        {
            change.discard_teaching(scope, message.message_id).await?;
            return Ok(texts::TEACHING_CHANGED.to_owned());
        }
        let score = current_score.filter(|_| mode == Mode::Teach).or(score);
        let format = signature.format;
        let now = self.clock.unix_seconds();
        let (blocked, (id, inserted)) = if both {
            let Some([blocked, taught]) = change
                .save_teaching_pair(scope, message.message_id, now, signature, score)
                .await?
            else {
                return Ok(texts::TEACHING_REPLAY.to_owned());
            };
            (Some(blocked), taught)
        } else {
            let Some(sample) = change
                .save_teaching(scope, mode, message.message_id, now, signature, score)
                .await?
            else {
                return Ok(texts::TEACHING_REPLAY.to_owned());
            };
            (None, sample)
        };
        if let Some(blocked) = blocked {
            return Ok(texts::teaching_pair_saved(
                blocked,
                (id, inserted),
                format,
                score,
                scope.chats.len(),
                prior.is_some(),
            ));
        }
        Ok(texts::teaching_saved(
            mode,
            (id, inserted),
            format,
            score,
            scope.chats.len(),
            teaching::strong_score(&self.settings, score),
            prior.is_some(),
        ))
    }

    async fn send_status_list(&self, scope: &Scope, actor: i64, message: &Message, page: usize) -> HandlerResult {
        const PAGE: usize = 8;
        let Ok(rules) = status::list(&self.db, scope, self.clock.unix_seconds()).await else {
            self.send_to_message(message, texts::TEACHING_FAILED, None, true)
                .await?;
            return Ok(());
        };
        let pages = rules.len().div_ceil(PAGE);
        let rows = rules.chunks(PAGE).nth(page - 1).unwrap_or_default();
        let ids: Vec<_> = rows
            .iter()
            .filter_map(|rule| rule.emoji_id.as_deref())
            .filter(|id| status::valid_id(id))
            .collect();
        let icons = if ids.is_empty() {
            Default::default()
        } else {
            let icons = timeout(Duration::from_secs(4), self.bot.status_icons(&ids))
                .await
                .unwrap_or_default();
            if !self.is_review_owner(actor, true).await {
                self.send_to_message(message, texts::TEACHING_DENIED, None, true)
                    .await?;
                return Ok(());
            }
            icons
        };
        let text = texts::status_list(rows, page, pages, &icons, true);
        if let Err(error) = self.send_to_message(message, &text, None, true).await {
            // Only a definitive entity rejection proves that Telegram did not deliver the first reply.
            let description = error.description.to_ascii_lowercase();
            if icons.is_empty()
                || error.code != 400
                || !["can't parse entities", "custom_emoji", "custom emoji", "tg-emoji"]
                    .iter()
                    .any(|reason| description.contains(reason))
            {
                return Err(error.into());
            }
            let fallback = if self.is_review_owner(actor, true).await {
                texts::status_list(rows, page, pages, &icons, false)
            } else {
                texts::TEACHING_DENIED.to_owned()
            };
            self.send_to_message(message, &fallback, None, true).await?;
        }
        Ok(())
    }

    async fn status_action(
        &self,
        scope: &Scope,
        actor: i64,
        message: &Message,
        args: &str,
        requested: Option<Action>,
    ) -> Result<String, DbError> {
        let body = head_authored(&message.raw);
        if body.has_media || body.has_rich_message || message.caption.is_some() {
            return Ok(texts::TEACH_STATUS_HELP.to_owned());
        }
        match requested {
            None | Some(Action::Help | Action::List(_)) => return Ok(texts::TEACH_STATUS_HELP.to_owned()),
            Some(Action::Remove(_) | Action::Add) => {}
        }
        let command = message.message_id;
        if self.db.seen_teaching_command(scope.admin, command).await? {
            return Ok(texts::TEACHING_REPLAY.to_owned());
        }
        if let Some(Action::Remove(rule)) = requested {
            let _change = self.db.teaching_change().await;
            if !self.is_review_owner(actor, true).await {
                return Ok(texts::TEACHING_DENIED.to_owned());
            }
            let removed = status::remove(&self.db, scope, command, rule, self.clock.unix_seconds()).await?;
            return Ok(texts::status_removed(rule, removed));
        }
        let mut words = args.split_whitespace();
        let (explicit, profile) = match (words.next(), words.next(), words.next()) {
            (Some("emoji"), Some(id), None) if status::valid_id(id) => (Some(id), None),
            (Some(id), None, None) if status::valid_id(id) => {
                let Ok(user) = id.parse::<i64>() else {
                    return Ok(texts::TEACH_STATUS_HELP.to_owned());
                };
                let Ok(Ok(chat)) = timeout(Duration::from_secs(4), self.bot.profile_chat(user)).await else {
                    return Ok(texts::TEACH_STATUS_UNAVAILABLE.to_owned());
                };
                (None, Some((user, chat)))
            }
            _ => return Ok(texts::TEACH_STATUS_HELP.to_owned()),
        };
        let current = |now| {
            explicit.or_else(|| {
                profile
                    .as_ref()
                    .and_then(|(user, chat)| status::emoji(chat, *user, now))
            })
        };
        let Some(emoji) = current(self.clock.unix_seconds()) else {
            return Ok(texts::TEACH_STATUS_UNAVAILABLE.to_owned());
        };
        let pack = timeout(Duration::from_secs(6), self.bot.status_pack(emoji))
            .await
            .unwrap_or_default();
        let _change = self.db.teaching_change().await;
        if !self.is_review_owner(actor, true).await {
            return Ok(texts::TEACHING_DENIED.to_owned());
        }
        let now = self.clock.unix_seconds();
        // The status may have expired during the pack lookup or the ownership check.
        if current(now).is_none() {
            return Ok(texts::TEACH_STATUS_UNAVAILABLE.to_owned());
        }
        let rule = status::teach(&self.db, scope, command, emoji, &pack, now).await?;
        Ok(texts::status_saved(rule))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn post(id: i64, text: &str) -> Value {
        json!({
            "message_id":id, "chat":{"id":-100111,"type":"supergroup"},
            "from":{"id":42,"is_bot":false}, "text":text,
        })
    }

    #[test]
    fn management_commands_do_not_become_examples() {
        let command = Message::from_raw(post(2, "/teach"));
        assert!(matches!(action(&command, ""), Some(Action::Help)));
        assert!(matches!(action(&command, "help"), Some(Action::Help)));
        assert!(matches!(action(&command, "list"), Some(Action::List(1))));
        assert!(matches!(action(&command, "LIST 2"), Some(Action::List(2))));
        assert!(matches!(action(&command, "remove 7"), Some(Action::Remove(7))));
        assert!(matches!(action(&command, "listing examples"), Some(Action::Add)));
        for args in [
            "remove",
            "remove -1",
            "remove 0",
            "remove 1 example",
            "list 0",
            "list +3",
            "list 1 2",
            "help 1",
        ] {
            assert!(action(&command, args).is_none(), "{args}");
        }
    }

    #[test]
    fn direct_caption_wins_and_rebases_the_hidden_link_in_utf16() {
        let prefix = "/teach@Example_bot  ";
        let mut raw = post(2, "");
        raw.as_object_mut().unwrap().remove("text");
        raw["caption"] = json!(format!("{prefix}🦀 Link"));
        raw["caption_entities"] = json!([
            {"type":"bot_command","offset":0,"length":prefix.len()-2},
            {"type":"text_link","offset":prefix.len()+3,"length":4,"url":"https://example.org/a"}
        ]);
        raw["photo"] = json!([{"file_id":"p","file_unique_id":"fixture"}]);
        raw["reply_to_message"] = post(1, "unrelated");
        let message = Message::from_raw(raw);
        let (_, args) = targets::command(&message, "example_bot").unwrap();
        let (sample, media) = selected_sample(&message, args).unwrap();
        assert_eq!(sample.text, "🦀 Link");
        assert_eq!(sample.entities.len(), 1);
        assert_eq!(sample.entities[0].offset, 3);
        assert_eq!(sample.entities[0].url.as_deref(), Some("https://example.org/a"));
        assert_eq!(media.unwrap().identity(), "fixture");
    }

    #[test]
    fn forwarded_reply_only_includes_its_own_content() {
        let mut raw = post(2, "/blacklist");
        let mut reply = post(1, "sample");
        reply["forward_origin"] = json!({"sender_user":{"first_name":"Example"}});
        reply["via_bot"] = json!({"username":"example_bot"});
        reply["quote"] = json!({"text":"excluded"});
        reply["external_reply"] = json!({"text":"excluded"});
        reply["reply_to_message"] = post(3, "excluded");
        reply["reply_markup"] = json!({"inline_keyboard":[[{"url":"https://example.org/offer"}]]});
        raw["reply_to_message"] = reply;
        let (sample, media) = selected_sample(&Message::from_raw(raw), "").unwrap();
        assert!(media.is_none());
        assert_eq!(
            sample,
            Authored {
                text: "sample".into(),
                button_urls: vec!["https://example.org/offer".into()],
                ..Authored::default()
            }
        );
    }

    #[test]
    fn invalid_replies_and_unsupported_attachments_are_not_selected() {
        for (field, value) in [
            ("chat", json!({"id":-100222,"type":"supergroup"})),
            ("message_id", json!(0)),
            ("has_protected_content", json!(true)),
            ("is_automatic_forward", json!(true)),
            ("forum_topic_created", json!({})),
            ("contact", json!({"phone_number":"invalid"})),
            ("document", json!({"mime_type":"application/pdf"})),
            ("text", json!(" ".repeat(10))),
            ("text", json!("X".repeat(4097))),
        ] {
            let mut raw = post(2, "/teach");
            raw["reply_to_message"] = post(1, "example");
            raw["reply_to_message"][field] = value;
            assert!(selected_sample(&Message::from_raw(raw), "").is_none(), "{field}");
        }
        let mut raw = post(2, "/teach");
        raw["reply_to_message"] = post(1, "unrelated");
        raw["sticker"] = json!({"file_id":"example"});
        assert!(selected_sample(&Message::from_raw(raw), "").is_none());
    }
}
