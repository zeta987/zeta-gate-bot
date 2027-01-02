use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write;

use crate::avatar_model::Style;
use crate::avatar_weights::weight;
use crate::db::learner::{Digest, RulePage};
use crate::learner::{self, Reply, Trigger};
use crate::spam::learned::Pattern;
use crate::tg::types::{CallbackQuery, InlineKeyboardMarkup, Message, SendMessageOptions};

use super::commands::{accessible_callback_message, callback_button};
use super::dispatch::{Dispatcher, HandlerResult};
use super::{targets, texts};

pub(crate) fn learner_digest_markup(digest: &Digest) -> InlineKeyboardMarkup {
    let mut rows = Vec::new();
    for (index, candidate) in digest.candidates.iter().enumerate() {
        if candidate.state != "pending" {
            continue;
        }
        let check = if candidate.selected { "☑" } else { "☐" };
        let mut row = vec![callback_button(
            format!("{check} 提案 {}", index + 1),
            format!("ls:{}", candidate.id),
        )];
        if candidate.pattern.is_some() {
            row.push(callback_button(
                "查看樣本",
                format!("la:{}:v{}.0", digest.id, candidate.id),
            ));
        }
        rows.push(row);
    }
    if !rows.is_empty() {
        rows.push(vec![
            callback_button("套用所選", format!("la:{}:a", digest.id)),
            callback_button("拒絕所選", format!("la:{}:r", digest.id)),
            callback_button("全選", format!("la:{}:s", digest.id)),
        ]);
    }
    InlineKeyboardMarkup { inline_keyboard: rows }
}

fn digest_text(digest: &Digest, closed: bool) -> String {
    let mut text = digest.rendered.clone();
    if digest.candidates.iter().any(|candidate| candidate.state != "pending") {
        text.push_str(if closed {
            "\n\n提案已全數處理"
        } else {
            "\n\n處理進度"
        });
        for (index, candidate) in digest.candidates.iter().enumerate() {
            let _ = write!(text, "\n{}. {}", index + 1, texts::learner_rule_state(&candidate.state));
        }
    }
    texts::utf16_prefix(&text, 4096).to_owned()
}

fn rule_markup(page: &RulePage, navigation_enabled: bool) -> InlineKeyboardMarkup {
    let mut rows: Vec<_> = page
        .rules
        .iter()
        .filter(|rule| matches!(rule.state.as_str(), "shadow" | "active" | "suspended"))
        .map(|rule| {
            vec![callback_button(
                format!("⏸ 停用 #{}", rule.id),
                format!("lw:d:{}:{}", rule.id, page.page),
            )]
        })
        .collect();
    rows.extend(
        page.features
            .iter()
            .filter(|rule| matches!(rule.state.as_str(), "shadow" | "suspended"))
            .map(|rule| {
                vec![callback_button(
                    format!("⏸ 停用特徵 #{}", rule.id),
                    format!("lw:d:-{}:{}", rule.id, page.page),
                )]
            }),
    );
    for rule in &page.joins {
        super::append_join_rule_buttons(&mut rows, rule);
    }
    let mut navigation = Vec::new();
    if navigation_enabled && page.page > 0 {
        navigation.push(callback_button("上一頁", format!("lw:p:{}", page.page - 1)));
    }
    if navigation_enabled && page.page + 1 < page.pages {
        navigation.push(callback_button("下一頁", format!("lw:p:{}", page.page + 1)));
    }
    if !navigation.is_empty() {
        rows.push(navigation);
    }
    let (label, action) = if page.paused {
        ("▶️ 恢復影子比對與送審", "r")
    } else {
        ("🛑 暫停影子比對與送審", "s")
    };
    rows.push(vec![callback_button(label, format!("lw:{action}:{}", page.page))]);
    InlineKeyboardMarkup { inline_keyboard: rows }
}

impl Dispatcher {
    pub(super) async fn learner_admin(&self, chat: i64, user: i64) -> bool {
        match self.bot.get_chat_member(chat, user).await {
            Ok(member) => matches!(member.status.as_str(), "creator" | "administrator"),
            Err(error) => {
                tracing::warn!(chat, user, error = %error.code, "could not check learner administrator");
                false
            }
        }
    }

    pub(super) async fn cmd_learner(&self, message: &Message, name: &str, args: &str) {
        let Some(sender) = self.learner.as_ref() else { return };
        let allowed = self
            .learner_throttle
            .lock()
            .expect("learner command throttle poisoned")
            .allow(message);
        if allowed && let Err(error) = self.handle_learner_command(message, name, args, sender).await {
            log_handler_error(&error, "learner command failed");
        }
    }

    async fn handle_learner_command(
        &self,
        message: &Message,
        name: &str,
        args: &str,
        sender: &tokio::sync::mpsc::Sender<Trigger>,
    ) -> HandlerResult {
        let chat = message.chat.id;
        let reply = Reply {
            message_id: message.message_id,
            thread_id: if message.raw["is_topic_message"] == true {
                message.raw["message_thread_id"].as_i64()
            } else {
                None
            },
        };
        if targets::is_anonymous_admin(message) {
            self.bot
                .send_plain_message(chat, texts::LEARNER_ANONYMOUS, reply.options())
                .await?;
            return Ok(());
        }
        let actor = message
            .from
            .as_ref()
            .filter(|user| user.id > 0 && !user.is_bot && message.sender_chat.is_none());
        let Some(actor) = actor else {
            self.bot
                .send_plain_message(chat, texts::ADMIN_ONLY_COMMAND, reply.options())
                .await?;
            return Ok(());
        };
        if !self.learner_admin(chat, actor.id).await {
            self.bot
                .send_plain_message(chat, texts::ADMIN_ONLY_COMMAND, reply.options())
                .await?;
        } else if name == "digest" {
            if sender.try_send(Trigger::Manual(reply)).is_err() {
                learner::busy(
                    &self.bot,
                    &self.db,
                    &self.settings,
                    chat,
                    reply,
                    self.clock.unix_seconds(),
                    learner::BusyMetrics {
                        profile_queue_dropped: self
                            .moderation
                            .profile_queue
                            .as_ref()
                            .map_or(0, |queue| queue.dropped()),
                        join_language: self.verifier.join_language_counts(),
                    },
                )
                .await;
            }
        } else if let Some(page) = feedback_page(args) {
            let text = match page {
                Ok(page) => self.feedback_text(actor.id, page).await.unwrap_or_else(|error| {
                    tracing::warn!(%error, "could not read feedback summary");
                    texts::feedback::UNAVAILABLE.to_owned()
                }),
                Err(()) => texts::feedback::USAGE.to_owned(),
            };
            self.bot.send_plain_message(chat, &text, reply.options()).await?;
        } else {
            let pages = self.db.learner_rule_pages(None).await?;
            let footer = self.learner_list_footer().await;
            for page in pages {
                if page.page > 0 {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    if !self.learner_admin(chat, actor.id).await {
                        self.bot
                            .send_plain_message(chat, texts::ADMIN_ONLY_COMMAND, reply.options())
                            .await?;
                        break;
                    }
                }
                let markup = rule_markup(&page, false);
                let text = self.learner_list_text(&page, &footer, actor.id).await;
                // A callback must wait for its own registration, never for the entire list.
                let _edit = self.learner_edits.lock().await;
                let sent = self
                    .bot
                    .send_plain_message(
                        chat,
                        &text,
                        SendMessageOptions {
                            reply_markup: Some(&markup),
                            ..reply.options()
                        },
                    )
                    .await?;
                if sent.message_id <= 0 {
                    break;
                }
                self.db.learner_record_list(chat, sent.message_id).await?;
            }
        }
        Ok(())
    }

    async fn feedback_text(&self, actor: i64, page: usize) -> Result<String, crate::db::DbError> {
        let now = self.clock.unix_seconds();
        let observed: BTreeSet<_> = self.db.feedback_chats(now).await?.into_iter().collect();
        let mut authorized = Vec::new();
        for &source in observed
            .iter()
            .chain(self.settings.allowed_chat_ids.difference(&observed))
        {
            if crate::feedback::enabled(&self.settings, source) && self.learner_admin(source, actor).await {
                authorized.push(source);
            }
        }
        if authorized.is_empty() {
            return Ok(texts::feedback::NO_SOURCE.to_owned());
        }
        let Some(&chat) = authorized.get(page - 1) else {
            return Ok(texts::feedback::USAGE.to_owned());
        };
        let samples = self.db.feedback_samples(chat, now).await?;
        let summary = tokio::task::spawn_blocking(move || crate::feedback::Model::learn(&samples).summary()).await?;
        let messages = self.db.feedback_message_summary(chat, now).await?;
        let names = self.db.name_learning_counts(chat, now).await?;
        Ok(texts::feedback::report(
            chat,
            (page, authorized.len()),
            &summary,
            &messages,
            &names,
            self.settings.learner_profile_signals && self.verifier.name_review_enabled(chat),
            self.db.feedback_paused().await?,
        ))
    }

    pub(super) async fn on_learner_button(&self, query: &CallbackQuery, data: &str) {
        let notice = match self.handle_learner_button(query, data).await {
            Ok(notice) => notice,
            Err(error) => {
                log_handler_error(&error, "learner button failed");
                Some(texts::MOD_ACTION_FAILED)
            }
        };
        if let Err(error) = self
            .bot
            .answer_callback_query(&query.id, notice, notice.is_some())
            .await
        {
            tracing::warn!(error = %error.code, "could not answer learner button");
        }
    }

    async fn handle_learner_button(
        &self,
        query: &CallbackQuery,
        data: &str,
    ) -> Result<Option<&'static str>, super::dispatch::HandlerError> {
        let Some(admin_chat) = self
            .settings
            .admin_chat_id
            .filter(|&id| id != 0 && self.learner.is_some())
        else {
            return Ok(Some(texts::LEARNER_OFF));
        };
        if query.from.id <= 0 || query.from.is_bot || !self.learner_admin(admin_chat, query.from.id).await {
            return Ok(Some(texts::ADMIN_ONLY_COMMAND));
        }
        let Some(message) = accessible_callback_message(query).filter(|message| message.chat.id == admin_chat) else {
            return Ok(Some(texts::LEARNER_STALE));
        };
        let parts: Vec<_> = data.split(':').collect();
        let (run, toggle, action) = match parts.as_slice() {
            ["ls", id] if signed_id(id).is_some() => (None, signed_id(id), ""),
            ["la", id, action] if positive_id(id).is_some() => (positive_id(id), None, *action),
            ["lw", ..] => return self.learner_list_button(message, &parts[1..], query.from.id).await,
            _ => return Ok(Some(texts::LEARNER_STALE)),
        };
        let _edit = self.learner_edits.lock().await;
        let chat = message.chat.id;
        let id = message.message_id;
        let Some(mut digest) = self.db.learner_digest(chat, id, run, toggle, action == "s").await? else {
            return Ok(Some(texts::LEARNER_STALE));
        };
        if digest.candidates.iter().all(|candidate| candidate.state != "pending") {
            if !matches!(action, "" | "a" | "r" | "s") {
                return Ok(Some(texts::LEARNER_STALE));
            }
            self.bot
                .edit_plain_message(chat, id, &digest_text(&digest, true), &InlineKeyboardMarkup::default())
                .await?;
            return Ok(None);
        }
        match action {
            "a" | "r" => {
                let now = self.clock.unix_seconds();
                let selected: Vec<_> = digest
                    .candidates
                    .iter()
                    .filter(|c| c.state == "pending" && c.selected)
                    .map(|c| (c.id, c.pattern.clone()))
                    .collect();
                if selected.is_empty() {
                    return Ok(Some("請先勾選提案。"));
                }
                let (generation, choices) = if action == "a" {
                    let (generation, examples) = self.db.learner_examples(learner::since(&self.settings, now)).await?;
                    let choices = tokio::task::spawn_blocking(move || {
                        selected
                            .into_iter()
                            .map(|(id, pattern)| {
                                (id, pattern.is_none_or(|pattern| learner::recheck(pattern, &examples)))
                            })
                            .collect()
                    })
                    .await
                    .map_err(crate::db::DbError::from)?;
                    (Some(generation), choices)
                } else {
                    (None, selected.into_iter().map(|(id, _)| (id, true)).collect())
                };
                if !self
                    .db
                    .learner_decide(
                        digest.id,
                        choices,
                        generation,
                        self.settings.clone(),
                        self.clock.clone(),
                    )
                    .await?
                {
                    return Ok(Some(texts::LEARNER_RETRY));
                }
                let Some(updated) = self.db.learner_digest(chat, id, run, None, false).await? else {
                    return Ok(Some(texts::LEARNER_STALE));
                };
                digest = updated;
            }
            "" | "s" | "b" => {}
            action => return self.learner_sample_button(message, &digest, action).await,
        }
        let markup = learner_digest_markup(&digest);
        let text = digest_text(&digest, markup.inline_keyboard.is_empty());
        self.bot.edit_plain_message(chat, id, &text, &markup).await?;
        Ok(None)
    }

    async fn learner_sample_button(
        &self,
        message: &Message,
        digest: &Digest,
        action: &str,
    ) -> Result<Option<&'static str>, super::dispatch::HandlerError> {
        let (candidate_id, page) = if let Some(id) = action.strip_prefix('e') {
            (id, "0")
        } else if let Some(parts) = action.strip_prefix('v').and_then(|value| value.split_once('.')) {
            parts
        } else {
            return Ok(Some(texts::LEARNER_STALE));
        };
        let Some(candidate_id) = positive_id(candidate_id) else {
            return Ok(Some(texts::LEARNER_STALE));
        };
        if page.is_empty() || !page.bytes().all(|digit| digit.is_ascii_digit()) {
            return Ok(Some(texts::LEARNER_STALE));
        }
        let requested_page = page.parse::<usize>().unwrap_or(usize::MAX);
        let Some((index, candidate)) = digest
            .candidates
            .iter()
            .enumerate()
            .find(|(_, candidate)| candidate.id == candidate_id && candidate.state == "pending")
        else {
            return Ok(Some(texts::LEARNER_STALE));
        };

        let since = learner::since(&self.settings, self.clock.unix_seconds());
        let (_, examples) = self.db.learner_examples(since).await?;
        let Some(pattern) = &candidate.pattern else {
            return Ok(Some(texts::LEARNER_STALE));
        };
        let match_pattern = pattern.clone();
        let excerpts = tokio::task::spawn_blocking(move || learner::excerpts(match_pattern, examples))
            .await
            .map_err(crate::db::DbError::from)?;
        let total = excerpts.len();
        let page = requested_page.min(total.saturating_sub(1));
        let mut text = format!("提案 {} 的命中樣本", index + 1);
        let excerpt = if let Some(excerpt) = excerpts.get(page) {
            let _ = write!(text, "（第 {}/{total} 則）", page + 1);
            texts::learner_evidence(excerpt, 1000)
        } else {
            "目前沒有可顯示的樣本。".into()
        };
        let kind = match pattern {
            Pattern::Term { .. } => "字詞",
            Pattern::Template { .. } => "樣板",
        };
        let _ = write!(
            text,
            "\n{kind} {}\n\n{excerpt}",
            texts::learner_evidence(&pattern.display(), 140)
        );

        let sample_prefix = format!("la:{}:v{candidate_id}", digest.id);
        let mut navigation = Vec::new();
        if page > 0 {
            navigation.push(callback_button("◀ 上一則", format!("{sample_prefix}.{}", page - 1)));
        }
        if page + 1 < total {
            navigation.push(callback_button("下一則 ▶", format!("{sample_prefix}.{}", page + 1)));
        }
        let mut rows = Vec::new();
        if !navigation.is_empty() {
            rows.push(navigation);
        }
        rows.push(vec![callback_button("↩️ 返回摘要", format!("la:{}:b", digest.id))]);
        let markup = InlineKeyboardMarkup { inline_keyboard: rows };
        self.bot
            .edit_plain_message(message.chat.id, message.message_id, &text, &markup)
            .await?;
        Ok(None)
    }

    async fn learner_list_button(
        &self,
        message: &Message,
        parts: &[&str],
        actor: i64,
    ) -> Result<Option<&'static str>, super::dispatch::HandlerError> {
        let (disable, pause, page) = match parts {
            ["d", id, page] if signed_id(id).is_some() => (signed_id(id), None, *page),
            ["s", page] => (None, Some(true), *page),
            ["r", page] => (None, Some(false), *page),
            ["p", page] => (None, None, *page),
            _ => return Ok(Some(texts::LEARNER_STALE)),
        };
        let Ok(page) = page.parse() else {
            return Ok(Some(texts::LEARNER_STALE));
        };
        let _edit = self.learner_edits.lock().await;
        if !self.db.learner_is_list(message.chat.id, message.message_id).await? {
            return Ok(Some(texts::LEARNER_STALE));
        }
        if disable.is_some() || pause.is_some() {
            self.db.learner_controls(disable, pause).await?;
        }
        let page = self.db.learner_rule_page(page).await?;
        let footer = self.learner_list_footer().await;
        let text = self.learner_list_text(&page, &footer, actor).await;
        self.bot
            .edit_plain_message(message.chat.id, message.message_id, &text, &rule_markup(&page, true))
            .await?;
        Ok(None)
    }

    async fn learner_list_text(&self, page: &RulePage, footer: &str, actor: i64) -> String {
        let mut text = texts::learner_rule_list(page) + footer;
        if page.page == 0 {
            self.append_learner_stats(&mut text, actor).await;
            texts::feedback::append_hint(&mut text);
        }
        text
    }

    async fn append_learner_stats(&self, text: &mut String, actor: i64) {
        let now = self.clock.unix_seconds();
        let mut access = HashMap::new();
        let chats = if self
            .moderation
            .profile_queue
            .as_deref()
            .is_some_and(|q| q.avatar.get().is_some())
        {
            self.db.avatar_style_chats(now).await.unwrap_or_else(|error| {
                tracing::warn!(%error, "could not list avatar style samples");
                Vec::new()
            })
        } else {
            Vec::new()
        };
        let limit = 4096usize.saturating_sub(text.encode_utf16().count());
        let mut summary = String::new();
        let mut shown = HashSet::new();
        for chat in chats {
            if !crate::avatar::enabled(&self.settings, chat) {
                continue;
            }
            let allowed = self.learner_admin(chat, actor).await;
            access.insert(chat, allowed);
            if !allowed {
                continue;
            }
            let votes = match self.db.avatar_votes(chat, now).await {
                Ok(votes) => votes,
                Err(error) => {
                    tracing::warn!(%error, "could not read avatar style samples");
                    continue;
                }
            };
            let (Some(anime), Some(real)) = (weight(&votes, 0, Style::Anime), weight(&votes, 0, Style::Real)) else {
                continue;
            };
            if !texts::append_avatar_summary(&mut summary, limit, chat, anime, real) {
                break;
            }
            shown.insert(chat);
            if shown.len() == 4 {
                break;
            }
        }
        text.push_str(&summary);
        let limit = limit.saturating_sub(summary.encode_utf16().count());
        let Some(scope) = crate::teaching::Scope::configured(&self.settings)
            .filter(|_| self.settings.join_rule_learning() && limit > 0)
        else {
            return;
        };
        let inputs = match self
            .db
            .join_rule_inputs(self.settings.clone(), learner::since(&self.settings, now), now)
            .await
        {
            Ok(inputs) => inputs,
            Err(error) => {
                tracing::warn!(%error, "could not read emoji learning progress");
                return;
            }
        };
        let coverage = self.db.control_coverage(now).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read control profile coverage");
            HashMap::new()
        });
        summary.clear();
        for chat in scope.chats {
            if (shown.len() == 4 && !shown.contains(&chat))
                || self.settings.is_profile_attribution_test_chat(chat)
                || !crate::learner_features::enabled(&self.settings, chat)
            {
                continue;
            }
            let progress = crate::join_rules::emoji_progress(&inputs.episodes, chat);
            let checked = coverage.get(&chat).copied();
            let activity = inputs.activity.get(&chat).copied();
            if progress.iter().all(Option::is_none) && checked.is_none() && activity.is_none() {
                continue;
            }
            let allowed = match access.get(&chat) {
                Some(&allowed) => allowed,
                None => self.learner_admin(chat, actor).await,
            };
            if !allowed {
                continue;
            }
            if !texts::append_emoji_progress(
                &mut summary,
                limit,
                chat,
                self.settings.learner_lookback_days,
                progress,
                checked,
                activity,
            ) {
                break;
            }
            shown.insert(chat);
        }
        text.push_str(&summary);
    }

    async fn learner_list_footer(&self) -> String {
        let mut text = String::new();
        match self.db.profile_signal_counts().await {
            Ok((confirmed, avatar)) => {
                let _ = write!(
                    text,
                    "\n\n個人檔案強訊號：已確認宣傳連結或帳號 {confirmed} 筆、共用大頭貼 {avatar} 筆"
                );
                if !self.settings.learner_profile_signals {
                    text.push_str("（已停止記錄）");
                }
            }
            Err(error) => tracing::warn!(%error, "could not read learner profile signal totals"),
        }
        text
    }
}

fn feedback_page(args: &str) -> Option<Result<usize, ()>> {
    let mut parts = args.split_whitespace();
    if parts.next()? != "feedback" {
        return None;
    }
    let page = parts.next().unwrap_or("1");
    if parts.next().is_some() || !page.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Err(()));
    }
    Some(page.parse().ok().filter(|&n| n > 0).ok_or(()))
}

fn log_handler_error(error: &super::dispatch::HandlerError, operation: &'static str) {
    match error {
        super::dispatch::HandlerError::Telegram(error) => tracing::warn!(error = %error.code, "{operation}"),
        error => tracing::warn!(%error, "{operation}"),
    }
}

fn positive_id(id: &str) -> Option<i64> {
    id.parse().ok().filter(|&id| id > 0)
}

fn signed_id(id: &str) -> Option<i64> {
    id.parse().ok().filter(|&id| id != 0 && id != i64::MIN)
}

#[cfg(test)]
mod tests {
    use super::feedback_page;

    #[test]
    fn feedback_preserves_legacy_arguments_and_requires_one_positive_page() {
        for args in ["", "2", "other", "feedbacks", "old feedback"] {
            assert_eq!(feedback_page(args), None);
        }
        assert_eq!(feedback_page("feedback"), Some(Ok(1)));
        assert_eq!(feedback_page(" feedback\t2 "), Some(Ok(2)));
        for args in [
            "feedback 0",
            "feedback -1",
            "feedback +1",
            "feedback 2 3",
            "feedback 999999999999999999999",
        ] {
            assert_eq!(feedback_page(args), Some(Err(())));
        }
    }
}
