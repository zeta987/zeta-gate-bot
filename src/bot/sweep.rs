mod actions;
mod card;
mod direct;
mod nominated;

use std::sync::Arc;
use std::time::Duration;

use tokio::time::timeout;

use crate::config::ModerationMode;
use crate::db::sweep_state::{NewSweep, SweepAction, SweepBatch, SweepCallback, SweepCandidate};
use crate::learner_features::{self, Identity};
use crate::tg::TgError;
use crate::tg::types::{CallbackQuery, ChatMember, Message, SendMessageOptions};

use self::card::SweepChoice;
use super::commands::accessible_callback_message;
use super::dispatch::{Dispatcher, HandlerResult};
use super::probe::{ordinary_probe_member, private_admin_chat};
use super::texts;

const PAGE: usize = 12;
const SWEEP_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const ROLE_TIMEOUT: Duration = Duration::from_secs(5);
const STALE: &str = "這個巡查操作已失效。";
const USAGE: &str = "請在私密管理員聊天室輸入 /sweep 群組ID。繼續巡查時可附上上一頁的游標。";

impl Dispatcher {
    pub(super) async fn cmd_sweep_status(&self, message: &Message, args: &str) -> HandlerResult {
        let chat = message.chat.id;
        if self.settings.admin_chat_id != Some(chat) || message.sender_chat.is_some() {
            return Ok(());
        }
        let Some(actor) = message.from.as_ref().filter(|user| user.id > 0 && !user.is_bot) else {
            return Ok(());
        };
        let Ok(id) = args.trim().parse::<i64>() else {
            return self.sweep_notice(chat, "請輸入 /sweepstatus 巡查編號。").await;
        };
        let Some(batch) = self.db.sweep_status(id, actor.id, chat).await? else {
            return self.sweep_notice(chat, STALE).await;
        };
        if !self.sweep_access(&batch).await {
            return Ok(());
        }
        let (source, username) = texts::CardIdentity::resolve_chat(&self.db, &self.bot, batch.source_chat_id).await;
        let (body, _, entities) = card::render(&batch, &source, username.as_deref(), None);
        self.bot
            .send_plain_card(chat, &body, SendMessageOptions::default(), entities, false)
            .await?;
        Ok(())
    }

    pub(super) async fn cmd_sweep(&self, message: &Message, args: &str) -> HandlerResult {
        if self.settings.admin_chat_id != Some(message.chat.id) || message.sender_chat.is_some() {
            return Ok(());
        }
        let Some(author) = message.from.as_ref().filter(|user| user.id > 0 && !user.is_bot) else {
            return Ok(());
        };
        let Some((source, after)) = parse_args(args) else {
            return self.sweep_notice(message.chat.id, USAGE).await;
        };
        if !self.sweep_admin_chat_is_private(message.chat.id).await {
            return self
                .sweep_notice(message.chat.id, "目前無法確認這是私密管理聊天室。")
                .await;
        }
        if !self.sweep_enabled(source, message.chat.id) {
            return self.sweep_notice(message.chat.id, "這個來源群組目前未開放巡查。").await;
        }
        if !self.sweep_authorized(source, author.id).await {
            return self
                .sweep_notice(message.chat.id, "巡查需要來源群組的群主，或有封鎖成員權限的管理員。")
                .await;
        }
        let Ok(permit) = Arc::clone(&self.sweep_slot).try_acquire_owned() else {
            return self.sweep_notice(message.chat.id, "已有巡查進行中。").await;
        };
        let task = self.clone();
        let admin = author.id;
        let destination = message.chat.id;
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = task.scan_sweep_page(source, admin, destination, after).await {
                tracing::warn!(%error, "could not build member sweep proposal");
            }
        });
        Ok(())
    }

    async fn scan_sweep_page(&self, chat: i64, actor: i64, destination: i64, after: i64) -> HandlerResult {
        if self.settings.is_profile_attribution_test_chat(chat) {
            return self.scan_attribution_test_page(chat, actor, destination, after).await;
        }
        let now = self.clock.unix_seconds();
        let page = self.db.sweep_roster_page(chat, after, PAGE, now).await?;
        let repeated = self
            .db
            .sweep_repeat_rejections(
                chat,
                now.saturating_sub(self.settings.learner_lookback_days * learner_features::DAY),
                now,
            )
            .await?;
        let mut candidates = Vec::new();
        let mut incomplete = 0;
        for row in page.rows {
            let user = row.user_id;
            let member = match self.sweep_member(chat, actor, user).await {
                Ok(Some(member)) => member,
                Ok(None) => continue,
                Err(_) => {
                    incomplete += 1;
                    continue;
                }
            };
            let (profile, photos) = tokio::join!(
                timeout(SWEEP_LOOKUP_TIMEOUT, self.bot.profile_chat(user)),
                timeout(SWEEP_LOOKUP_TIMEOUT, self.bot.profile_photos(user)),
            );
            let profile = profile
                .ok()
                .and_then(Result::ok)
                .filter(|profile| profile.id == user && profile.kind == "private");
            let photos = photos.ok().and_then(Result::ok);
            incomplete += usize::from(profile.is_none() || photos.is_none());
            let facts =
                learner_features::sweep_profile(&self.db, chat, &member.user, now, profile.as_ref(), photos.as_ref())
                    .await;
            let avatar_match = match &facts.avatar {
                Some(hash) => self.db.sweep_avatar_match(chat, user, hash, now).await.ok(),
                None => None,
            };
            let mut signals = row.signals;
            signals.repeat_rejection = repeated.contains(&user);
            signals.apply_identity(&Identity::from(&member.user));
            signals.apply_profile(&facts, avatar_match);
            if let Some(score) = signals.score() {
                candidates.push(SweepCandidate {
                    user_id: user,
                    name: super::targets::full_name(&member.user),
                    username: None,
                    joined_at: row.joined_at,
                    generation: row.generation,
                    score: score.score,
                    reasons: score.flags,
                    nomination: None,
                });
            }
        }
        if !self.sweep_enabled(chat, destination)
            || !self.sweep_authorized(chat, actor).await
            || !self.sweep_admin_chat_is_private(destination).await
        {
            return Ok(());
        }
        candidates.sort_unstable_by_key(|candidate| (std::cmp::Reverse(candidate.score), candidate.user_id));
        if !candidates.is_empty() {
            let batch = self
                .db
                .create_sweep(NewSweep {
                    source_chat_id: chat,
                    actor_id: actor,
                    card_chat_id: destination,
                    now: self.clock.unix_seconds(),
                    candidates,
                    nomination_snapshot: None,
                })
                .await?;
            if batch.entries.is_empty() {
                self.sweep_notice(destination, "候選的成員狀態已更新，請重新巡查。")
                    .await?;
            } else {
                let (source, username) = texts::CardIdentity::resolve_chat(&self.db, &self.bot, chat).await;
                let (body, markup, entities) =
                    card::render(&batch, &source, username.as_deref(), Some(self.clock.unix_seconds()));
                let sent = self
                    .bot
                    .send_plain_card(
                        destination,
                        &body,
                        SendMessageOptions {
                            reply_markup: Some(&markup),
                            ..Default::default()
                        },
                        entities,
                        false,
                    )
                    .await?;
                self.db
                    .anchor_sweep(batch.id, destination, sent.message_id, self.clock.unix_seconds())
                    .await?;
            }
        } else if incomplete > 0 {
            self.sweep_notice(
                destination,
                &format!("這一頁沒有已確認的巡查候選，有 {incomplete} 位成員的即時資料未能查完。"),
            )
            .await?;
        } else {
            self.sweep_notice(destination, "這一頁沒有符合條件的巡查候選。").await?;
        }
        if let Some(next) = page.next_after {
            self.sweep_notice(destination, &format!("下一頁 /sweep {chat} {next}"))
                .await?;
        }
        Ok(())
    }

    async fn sweep_member(&self, chat: i64, actor: i64, user: i64) -> Result<Option<ChatMember>, TgError> {
        if user == actor {
            return Ok(None);
        }
        let member = timeout(SWEEP_LOOKUP_TIMEOUT, self.bot.get_chat_member(chat, user))
            .await
            .map_err(|_| TgError::new(0, "sweep membership lookup timed out"))??;
        Ok(ordinary_probe_member(&member, user).then_some(member))
    }

    async fn scan_attribution_test_page(&self, chat: i64, actor: i64, destination: i64, after: i64) -> HandlerResult {
        if !self.private_attribution_test_source(chat).await {
            return self.sweep_notice(destination, "目前無法確認私密測試群。").await;
        }
        let now = self.clock.unix_seconds();
        let record = self.profile_attribution_test.lock().unwrap().clone();
        let Some(record) = record.filter(|record| record.source == chat && record.expires_at > now) else {
            return self
                .sweep_notice(destination, "巡查測試：目前沒有有效的頻道歸因。")
                .await;
        };
        let page = self.db.sweep_roster_page(chat, after, PAGE, now).await?;
        let mut matches = Vec::new();
        for row in page.rows {
            let Ok(Some(member)) = self.sweep_member(chat, actor, row.user_id).await else {
                continue;
            };
            let Ok(Ok(profile)) = timeout(SWEEP_LOOKUP_TIMEOUT, self.bot.profile_chat(row.user_id)).await else {
                continue;
            };
            if let Some(facts) = learner_features::test_sweep_profile(
                &self.db,
                chat,
                &member.user,
                now,
                &profile,
                (record.channel, &record.handle),
            )
            .await
            {
                let mut signals = crate::db::sweep_scoring::SweepSignals::default();
                signals.apply_profile(&facts, None);
                if signals.score().is_some() {
                    matches.push(row.user_id.to_string());
                }
            }
        }
        if !self.private_attribution_test_source(chat).await
            || !self.sweep_authorized(chat, actor).await
            || !self.sweep_admin_chat_is_private(destination).await
        {
            return Ok(());
        }
        let still_current = record.expires_at > self.clock.unix_seconds()
            && self.profile_attribution_test.lock().unwrap().as_ref() == Some(&record);
        if !still_current {
            return self
                .sweep_notice(destination, "測試歸因已更新或到期，請重新巡查。")
                .await;
        }
        let mut text = if matches.is_empty() {
            "巡查測試：本頁沒有命中測試頻道歸因。".to_owned()
        } else {
            format!("巡查測試命中：已確認的個人頻道歸因。\n成員 ID：{}", matches.join("、"))
        };
        if let Some(next) = page.next_after {
            text.push_str(&format!("\n下一頁 /sweep {chat} {next}"));
        }
        self.sweep_notice(destination, &text).await
    }

    pub(super) async fn on_sweep_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let actor = query.from.id;
        let (Some(message), Some((id, version, nominated, choice))) =
            (accessible_callback_message(query), card::parse(data))
        else {
            return self.answer_sweep(query, STALE).await;
        };
        if query.from.is_bot || actor <= 0 || self.settings.admin_chat_id != Some(message.chat.id) {
            return self.answer_sweep(query, STALE).await;
        }
        let callback = SweepCallback {
            id,
            actor_id: actor,
            card_chat_id: message.chat.id,
            card_message_id: message.message_id,
            version,
        };
        let now = self.clock.unix_seconds();
        let Some(batch) = self.db.sweep_callback_batch(callback, now).await? else {
            return self.answer_sweep(query, STALE).await;
        };
        let source = batch.source_chat_id;
        if batch.nominated() != nominated
            || self.settings.is_profile_attribution_test_chat(source)
            || (nominated && query.from.raw["is_bot"] != false)
            || !self.sweep_access(&batch).await
        {
            return self.answer_sweep(query, STALE).await;
        }
        let now = self.clock.unix_seconds();
        if batch.version != callback.version {
            let (label, username) = texts::CardIdentity::resolve_chat(&self.db, &self.bot, source).await;
            self.render_sweep(&batch, &label, username.as_deref()).await.ok();
            return self.answer_sweep(query, STALE).await;
        }
        let changed = match choice {
            SweepChoice::Select(selection) => self.db.select_sweep(callback, selection, now).await?,
            SweepChoice::Skip => self.db.skip_sweep(callback, now).await?,
            SweepChoice::Apply(action) => {
                let (title, username) = if action == SweepAction::Kick {
                    let Some(chat) = timeout(ROLE_TIMEOUT, self.bot.get_chat(source))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .filter(|chat| chat.id == source && chat.kind == "supergroup")
                    else {
                        return self.answer_sweep(query, "只有已確認的超級群組支援限時移出。").await;
                    };
                    (chat.title.filter(|title| !title.trim().is_empty()), chat.username)
                } else {
                    (None, None)
                };
                let decided_at = self.clock.unix_seconds();
                let Some(claimed) = self.db.claim_sweep(callback, action, decided_at).await? else {
                    return self.answer_sweep(query, STALE).await;
                };
                let task = self.clone();
                tokio::spawn(async move {
                    if let Err(error) = task
                        .finish_sweep(claimed, action, decided_at, title, username.as_deref())
                        .await
                    {
                        tracing::warn!(%error, "could not complete sweep batch");
                    }
                });
                return self.answer_sweep(query, "開始處理已勾選的對象。").await;
            }
        };
        let reply = if changed.is_some() { "已更新。" } else { STALE };
        if let Some(current) = changed {
            let (label, username) = texts::CardIdentity::resolve_chat(&self.db, &self.bot, source).await;
            self.render_sweep(&current, &label, username.as_deref()).await?;
        }
        self.answer_sweep(query, reply).await
    }

    async fn finish_sweep(
        &self,
        batch: SweepBatch,
        action: SweepAction,
        decided_at: i64,
        title: Option<String>,
        username: Option<&str>,
    ) -> HandlerResult {
        let (source, resolved_username) = match title {
            Some(title) => (texts::card_chat_plain(batch.source_chat_id, &title), None),
            None => texts::CardIdentity::resolve_chat(&self.db, &self.bot, batch.source_chat_id).await,
        };
        let username = username.or(resolved_username.as_deref());
        self.render_sweep(&batch, &source, username).await.ok();
        let mut save_error = None;
        for entry in &batch.entries {
            let result = self
                .apply_sweep_target(&batch, &entry.candidate, action, decided_at)
                .await;
            if let Err(error) = self
                .db
                .record_sweep_result(
                    batch.id,
                    entry.candidate.user_id,
                    result,
                    action,
                    self.clock.unix_seconds(),
                )
                .await
            {
                save_error = Some(error);
                break;
            }
        }
        if self.sweep_admin_chat_is_private(batch.card_chat_id).await {
            self.render_sweep(&batch, &source, username).await?;
        }
        if let Some(error) = save_error {
            return Err(error.into());
        }
        Ok(())
    }

    pub(super) async fn render_sweep(&self, batch: &SweepBatch, source: &str, username: Option<&str>) -> HandlerResult {
        // A claim contains only the frozen work list. Serialize edits and reload the
        // bound card here so a slower worker cannot replace a newer selection.
        let _guard = self.sweep_edits.lock().await;
        if let Some(id) = batch.card_message_id
            && let Some(current) = self
                .db
                .sweep_status(batch.id, batch.actor_id, batch.card_chat_id)
                .await?
            && current.card_message_id == Some(id)
            && current.source_chat_id == batch.source_chat_id
        {
            let (body, markup, entities) = card::render(&current, source, username, Some(self.clock.unix_seconds()));
            self.bot
                .edit_plain_card(batch.card_chat_id, id, &body, &markup, entities)
                .await?;
        }
        Ok(())
    }

    fn sweep_enabled(&self, source: i64, destination: i64) -> bool {
        source < 0
            && source != destination
            && self.settings.chat_allowed(source)
            && self.settings.moderation_mode_for(source) != ModerationMode::Off
            && self.settings.admin_chat_id == Some(destination)
    }

    async fn sweep_authorized(&self, chat: i64, actor: i64) -> bool {
        matches!(
            timeout(ROLE_TIMEOUT, self.has_current_moderation_rights(chat, actor)).await,
            Ok(true)
        )
    }

    pub(super) async fn sweep_access(&self, batch: &SweepBatch) -> bool {
        self.sweep_enabled(batch.source_chat_id, batch.card_chat_id)
            && self.sweep_authorized(batch.source_chat_id, batch.actor_id).await
            && if batch.nominated() {
                !self.settings.is_profile_attribution_test_chat(batch.source_chat_id)
                    && self.is_review_owner(batch.actor_id, true).await
            } else {
                self.sweep_admin_chat_is_private(batch.card_chat_id).await
            }
    }

    async fn sweep_admin_chat_is_private(&self, chat: i64) -> bool {
        timeout(ROLE_TIMEOUT, self.bot.get_chat(chat))
            .await
            .is_ok_and(|result| result.is_ok_and(|profile| profile.id == chat && private_admin_chat(&profile)))
    }

    async fn answer_sweep(&self, query: &CallbackQuery, text: &str) -> HandlerResult {
        self.bot.answer_callback_query(&query.id, Some(text), false).await?;
        Ok(())
    }

    async fn sweep_notice(&self, chat: i64, text: &str) -> HandlerResult {
        self.bot
            .send_plain_message(chat, text, SendMessageOptions::default())
            .await?;
        Ok(())
    }
}

fn parse_args(args: &str) -> Option<(i64, i64)> {
    let mut parts = args.split_ascii_whitespace();
    let chat: i64 = parts.next()?.parse().ok()?;
    let after: i64 = parts.next().map_or(Some(0), |part| part.parse().ok())?;
    (chat < 0 && after >= 0 && parts.next().is_none()).then_some((chat, after))
}
