//! Explicit examples selected by the current owner inside the private review group.

use std::time::Duration;

use tokio::time::timeout;

use super::dispatch::{Dispatcher, HandlerResult, is_group};
use super::probe::private_admin_chat;
use super::unban::owner_command_actor;
use super::{targets, texts};
use crate::config::{LlmMode, LlmProvider};
use crate::db::{DbError, TeachingListItem};
use crate::judge::{self, JudgeInput, JudgeOutcome};
use crate::model::Authored;
use crate::status;
use crate::teaching::{self, Mode, Scope};
use crate::tg::extract::{head_authored, utf16_slice};
use crate::tg::media::MediaRef;
use crate::tg::types::{Message, SendMessageOptions};

enum Action<'a> {
    Help,
    List(Option<usize>, &'a str),
    Remove(i64),
    Add,
}

fn action<'a>(message: &Message, args: &'a str) -> Option<Action<'a>> {
    let args = args.trim();
    let mut words = args.split_whitespace();
    let verb = words.next().unwrap_or_default();
    if ["list", "remove", "help"].iter().any(|s| verb.eq_ignore_ascii_case(s)) {
        let sample = head_authored(&message.raw);
        if sample.has_media || sample.has_rich_message {
            return None;
        }
        let arg = words.next();
        if verb.eq_ignore_ascii_case("list") {
            let Some(first) = arg else {
                return Some(Action::List(None, ""));
            };
            let rest = args[verb.len()..].trim_start();
            if first.bytes().all(|b| b.is_ascii_digit()) {
                let page = first.parse().ok().filter(|&page| page > 0)?;
                return Some(Action::List(Some(page), rest[first.len()..].trim_start()));
            }
            if first
                .strip_prefix(['+', '-'])
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            {
                return None;
            }
            return Some(Action::List(None, rest));
        }
        if words.next().is_some() || arg.is_some_and(|s| !s.bytes().all(|c| c.is_ascii_digit())) {
            return None;
        }
        return match verb.to_ascii_lowercase().as_str() {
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

// A repeated submission can enable plain bio review, but cannot revoke it.
// The writer checks that this exact blacklist row survived before replying.
fn receipt_material(signature: &teaching::Signature, blacklist: Option<&teaching::Sample>) -> texts::TeachingMaterial {
    let retained = blacklist.filter(|row| row.command_id > 0 && row.signature.plain_bio_review());
    texts::teaching_material(retained.map_or(signature, |row| &row.signature))
}

impl Dispatcher {
    pub(super) async fn start_teaching_material(&self, message: &Message, payload: &str) -> HandlerResult {
        let Some(actor) = owner_command_actor(message) else {
            return Ok(());
        };
        if message.chat.kind != "private"
            || message.message_id <= 0
            || message.text.is_none()
            || message.caption.is_some()
            || !payload.bytes().all(|b| b.is_ascii_digit())
        {
            return Ok(());
        }
        let Some(id) = payload.parse::<i64>().ok().filter(|&id| id > 0) else {
            return Ok(());
        };
        let Some(scope) = Scope::configured(&self.settings) else {
            return Ok(());
        };
        // The public link only selects a material. The current review owner
        // must still be authorized when each private message is sent.
        if !self.command_allowed(message) || !self.is_review_owner(actor, true).await {
            return Ok(());
        }
        let Some(original) = self.db.teaching_original(&scope, id).await? else {
            self.bot
                .send_plain_message(
                    actor,
                    texts::TEACHING_ORIGINAL_UNAVAILABLE,
                    SendMessageOptions::default(),
                )
                .await?;
            return Ok(());
        };
        for part in texts::teaching_original_parts(id, &original) {
            if !self.is_review_owner(actor, true).await
                || self.db.teaching_original(&scope, id).await?.as_ref() != Some(&original)
            {
                break;
            }
            self.bot
                .send_plain_message(actor, &part, SendMessageOptions::default())
                .await?;
        }
        Ok(())
    }

    pub(super) async fn cmd_teaching(&self, message: &Message, name: &str, args: &str) -> HandlerResult {
        let Some(actor) = owner_command_actor(message) else {
            return Ok(());
        };
        if !is_group(&message.chat) || !private_admin_chat(&message.chat) || message.message_id <= 0 {
            return Ok(());
        }
        // Retired commands never interpret their payload as a sample or a withdrawal.
        let legacy = matches!(name, "black" | "blacklist" | "teach");
        let requested = if legacy { None } else { action(message, args) };
        // Do not quote a search phrase in the bot's response.
        let reply = name != "teachall"
            || !args
                .split_whitespace()
                .next()
                .is_some_and(|verb| verb.eq_ignore_ascii_case("list"));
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
            self.send_to_message(message, texts::TEACHING_BUSY, None, reply).await?;
            return Ok(());
        }
        let guard = if matches!(requested, Some(Action::Add)) {
            Some(self.verifier.user_lock(message.chat.id, actor).await)
        } else {
            None
        };
        let response = if !self.is_review_owner(actor, true).await {
            texts::TEACHING_DENIED.to_owned()
        } else if legacy {
            texts::TEACHING_MIGRATED.to_owned()
        } else if let Some(scope) = Scope::configured(&self.settings) {
            if name == "teachstatus"
                && message.caption.is_none()
                && let Some(Action::List(page, "")) = requested
            {
                return self.send_status_list(&scope, actor, message, page).await;
            }
            if name == "teachall"
                && let Some(Action::List(page, query)) = requested
            {
                return self.send_teaching_list(&scope, actor, message, page, query).await;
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
        self.send_to_message(message, &response, None, reply).await?;
        Ok(())
    }

    async fn teaching_action(
        &self,
        scope: &Scope,
        name: &str,
        actor: i64,
        message: &Message,
        args: &str,
        requested: Option<Action<'_>>,
    ) -> Result<String, DbError> {
        if name == "teachstatus" {
            return self.status_action(scope, actor, message, args, requested).await;
        }
        match requested {
            None | Some(Action::Help | Action::List(..)) => return Ok(texts::TEACH_ALL_HELP.to_owned()),
            Some(Action::Remove(id)) => {
                let change = self.db.teaching_change().await;
                if self.db.seen_teaching_command(scope.admin, message.message_id).await? {
                    return Ok(texts::TEACHING_REPLAY.to_owned());
                }
                if !self.is_review_owner(actor, true).await {
                    return Ok(texts::TEACHING_DENIED.to_owned());
                }
                let removed = change.remove_teaching_pair(scope, id, message.message_id).await?;
                return Ok(texts::teaching_pair_removed(id, removed));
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
            let mut signature = teaching::Signature::build(&key, &authored, file.as_ref(), bytes.as_deref())?;
            signature.enable_plain_bio_review(&authored);
            let find = |mode| {
                before
                    .iter()
                    .find(|row| row.mode == mode && row.signature.same_material(&signature))
            };
            let blacklist = find(Mode::Blacklist);
            let material = receipt_material(&signature, blacklist);
            let teach = find(Mode::Teach);
            let score = teach
                .filter(|row| row.command_id > 0)
                .and_then(|row| row.score)
                .filter(|score| (0.0..=1.0).contains(score));
            let state = (blacklist.map(|row| row.id), teach.map(|row| row.id), score);
            let submission = teaching::Submission::new(signature, &authored, false);
            Some((submission, authored, file, bytes, material, state))
        })
        .await;
        let Ok(Some((submission, authored, file, bytes, material, (blacklist_before, teach_before, manual_score)))) =
            prepared
        else {
            return Ok(texts::TEACHING_INVALID.to_owned());
        };
        let identity = submission.signature.identity();
        let assessor = self.moderation.judge.as_deref().filter(|_| {
            manual_score.is_none()
                && self.settings.llm_mode != LlmMode::Off
                && self.settings.llm_provider == LlmProvider::Gemini
        });
        let score = if let Some(judge) = assessor {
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
            manual_score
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
        let score = current_score.or(score);
        let now = self.clock.unix_seconds();
        let Some([blocked, taught]) = change
            .save_teaching_pair(scope, message.message_id, now, submission, score)
            .await?
        else {
            return Ok(texts::TEACHING_REPLAY.to_owned());
        };
        Ok(texts::teaching_pair_saved(
            blocked,
            taught,
            material,
            score,
            scope.chats.len(),
            assessor.is_some(),
        ))
    }

    async fn send_teaching_list(
        &self,
        scope: &Scope,
        actor: i64,
        message: &Message,
        requested: Option<usize>,
        query: &str,
    ) -> HandlerResult {
        let (total, items) = match self.db.search_teaching(scope, requested, query).await {
            Ok(results) => results,
            Err(error) => {
                tracing::warn!(%error, "could not list teaching materials");
                self.send_to_message(message, texts::TEACHING_FAILED, None, false)
                    .await?;
                return Ok(());
            }
        };
        let mut chunks = items.chunks(TeachingListItem::PAGE_SIZE);
        // Empty and out-of-range requests still need one response.
        for index in 0..chunks.len().max(1) {
            if index > 0 {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if !self.is_review_owner(actor, true).await {
                    self.send_to_message(message, texts::TEACHING_DENIED, None, false)
                        .await?;
                    break;
                }
            }
            let text = texts::teaching_pair_list(
                scope.admin,
                &self.bot.username,
                total,
                chunks.next().unwrap_or_default(),
                requested.unwrap_or(index + 1),
                !query.is_empty(),
                requested.is_some(),
            );
            self.send_to_message(message, &text, None, false).await?;
        }
        Ok(())
    }

    async fn send_status_list(
        &self,
        scope: &Scope,
        actor: i64,
        message: &Message,
        requested: Option<usize>,
    ) -> HandlerResult {
        const PAGE: usize = 8;
        let Ok(rules) = status::list(&self.db, scope, self.clock.unix_seconds()).await else {
            self.send_to_message(message, texts::TEACHING_FAILED, None, true)
                .await?;
            return Ok(());
        };
        let pages = rules.len().div_ceil(PAGE);
        let first = requested.unwrap_or(1);
        for page in first..=requested.unwrap_or(pages.max(1)) {
            if page > first {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if !self.is_review_owner(actor, true).await {
                    self.send_to_message(message, texts::TEACHING_DENIED, None, true)
                        .await?;
                    break;
                }
            }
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
                    break;
                }
                icons
            };
            let text = texts::status_list(rows, page, pages, &icons, true, requested.is_some());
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
                if !self.is_review_owner(actor, true).await {
                    self.send_to_message(message, texts::TEACHING_DENIED, None, true)
                        .await?;
                    break;
                }
                let fallback = texts::status_list(rows, page, pages, &icons, false, requested.is_some());
                self.send_to_message(message, &fallback, None, true).await?;
            }
        }
        Ok(())
    }

    async fn status_action(
        &self,
        scope: &Scope,
        actor: i64,
        message: &Message,
        args: &str,
        requested: Option<Action<'_>>,
    ) -> Result<String, DbError> {
        let body = head_authored(&message.raw);
        if body.has_media || body.has_rich_message || message.caption.is_some() {
            return Ok(texts::TEACH_STATUS_HELP.to_owned());
        }
        match requested {
            None | Some(Action::Help | Action::List(..)) => return Ok(texts::TEACH_STATUS_HELP.to_owned()),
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

    #[tokio::test]
    async fn repeated_formatted_copy_reports_the_retained_blacklist_use() {
        let db = crate::db::Db::open(":memory:").await.unwrap();
        let scope = Scope {
            admin: -100111,
            chats: vec![-100112, -100113],
        };
        let mut authored = Authored {
            text: "招募兼職每天三百元".into(),
            ..Default::default()
        };
        for (command, kind) in [(1, None), (2, Some("code")), (3, Some("spoiler"))] {
            authored.entities = kind
                .into_iter()
                .map(|kind| crate::model::TextEntity {
                    kind: kind.into(),
                    length: authored.text.encode_utf16().count(),
                    ..Default::default()
                })
                .collect();
            let mut signature = teaching::Signature::build(b"test", &authored, None, None).unwrap();
            signature.enable_plain_bio_review(&authored);
            assert_eq!(signature.plain_bio_review(), kind.is_none());
            let before = db.teaching_samples(&scope).await.unwrap();
            let material = receipt_material(&signature, before.iter().find(|row| row.mode == Mode::Blacklist));
            let [blocked, taught] = db
                .teaching_change()
                .await
                .save_teaching_pair(&scope, command, 100, signature, None)
                .await
                .unwrap()
                .unwrap();
            let after = db.teaching_samples(&scope).await.unwrap();
            let saved = &after.iter().find(|row| row.id == blocked.0).unwrap().signature;
            assert!(saved.plain_bio_review());
            let receipt = |material| texts::teaching_pair_saved(blocked, taught, material, None, 2, false);
            assert_eq!(receipt(material), receipt(texts::teaching_material(saved)));
        }
    }

    #[test]
    fn management_commands_do_not_become_examples() {
        let command = Message::from_raw(post(2, "/teachall"));
        let parse = |args| action(&command, args);
        assert!(matches!(parse(""), Some(Action::Help)));
        assert!(matches!(parse("help"), Some(Action::Help)));
        assert!(matches!(parse("list"), Some(Action::List(None, ""))));
        assert!(matches!(parse("LIST 2"), Some(Action::List(Some(2), ""))));
        assert!(matches!(parse("list two words"), Some(Action::List(None, "two words"))));
        assert!(matches!(
            parse("list 2 two words"),
            Some(Action::List(Some(2), "two words"))
        ));
        assert!(matches!(parse("list 1 123"), Some(Action::List(Some(1), "123"))));
        assert!(matches!(parse("remove 7"), Some(Action::Remove(7))));
        assert!(matches!(parse("listing examples"), Some(Action::Add)));
        for args in [
            "remove",
            "remove -1",
            "remove 0",
            "remove 1 example",
            "remove blacklist 1",
            "remove teach 2",
            "list 0",
            "list +3",
            "list -1 keyword",
            "help 1",
        ] {
            assert!(parse(args).is_none(), "{args}");
        }
    }

    #[test]
    fn direct_caption_wins_and_rebases_the_hidden_link_in_utf16() {
        let prefix = "/teachall@Example_bot  ";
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
        let mut raw = post(2, "/teachall");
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
            let mut raw = post(2, "/teachall");
            raw["reply_to_message"] = post(1, "example");
            raw["reply_to_message"][field] = value;
            assert!(selected_sample(&Message::from_raw(raw), "").is_none(), "{field}");
        }
        let mut raw = post(2, "/teachall");
        raw["reply_to_message"] = post(1, "unrelated");
        raw["sticker"] = json!({"file_id":"example"});
        assert!(selected_sample(&Message::from_raw(raw), "").is_none());
    }
}
