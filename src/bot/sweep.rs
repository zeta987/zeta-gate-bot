mod actions;
mod card;
mod chooser;
mod direct;
mod nominated;
mod report;
mod source;

use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, sleep, sleep_until, timeout};

use crate::config::ModerationMode;
use crate::db::sweep_scoring::SweepRosterRow;
use crate::db::sweep_state::{NewSweep, SweepAction, SweepBatch, SweepCallback, SweepCandidate};
use crate::feedback;
use crate::learner_features::{self, Identity};
use crate::tg::TgError;
use crate::tg::types::{CallbackQuery, ChatMember, Message, SendMessageOptions};

use self::card::SweepChoice;
pub(super) use self::chooser::SweepChoices;
use self::report::SweepReport;
use self::source::Source;
use super::commands::accessible_callback_message;
use super::dispatch::{Dispatcher, HandlerError, HandlerResult};
use super::probe::{ordinary_probe_member, private_admin_chat};
use super::texts;

const PAGE: usize = 12;
const CARD_INTERVAL: Duration = Duration::from_secs(3);
const MAX_SWEEP_WAIT: Duration = Duration::from_secs(30);
const SWEEP_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const ROLE_TIMEOUT: Duration = Duration::from_secs(5);
const STALE: &str = "這個巡查操作已失效。";
const BUSY: &str = "已有巡查進行中。";

struct SweepHistory {
    repeated: HashSet<i64>,
    feedback: Option<feedback::Model>,
}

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
        let Some((source, after)) = source::parse(args) else {
            return self.sweep_notice(message.chat.id, texts::SWEEP_USAGE).await;
        };
        if !self.sweep_admin_chat_is_private(message.chat.id).await {
            return self
                .sweep_notice(message.chat.id, "目前無法確認這是私密管理聊天室。")
                .await;
        }
        let source = match source {
            Source::Id(id) => id,
            Source::Handle(handle) => {
                let Some(id) = source::resolve_handle(&self.bot, handle).await else {
                    return self.sweep_notice(message.chat.id, texts::SWEEP_SOURCE_NOT_FOUND).await;
                };
                id
            }
            Source::Search(term) => return self.search_sweep_sources(message.chat.id, author.id, term).await,
            Source::WebPeer(peer) => {
                let candidates = vec![-peer, -1_000_000_000_000 - peer];
                return self
                    .choose_sweep_source(message.chat.id, author.id, "", candidates)
                    .await;
            }
        };
        if !self.sweep_enabled(source, message.chat.id) {
            return self.sweep_notice(message.chat.id, "這個來源群組目前未開放巡查。").await;
        }
        if !self.sweep_authorized(source, author.id).await {
            return self
                .sweep_notice(message.chat.id, "巡查需要來源群組的群主，或有封鎖成員權限的管理員。")
                .await;
        }
        if !self.start_sweep(source, author.id, message.chat.id, after) {
            return self.sweep_notice(message.chat.id, BUSY).await;
        }
        Ok(())
    }

    fn start_sweep(&self, source: i64, admin: i64, destination: i64, after: i64) -> bool {
        let Ok(permit) = Arc::clone(&self.sweep_slot).try_acquire_owned() else {
            return false;
        };
        let task = self.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = task.scan_sweep(source, admin, destination, after).await {
                tracing::warn!(%error, "could not build member sweep proposal");
            }
        });
        true
    }

    async fn scan_sweep(&self, chat: i64, actor: i64, destination: i64, mut after: i64) -> HandlerResult {
        if self.settings.is_profile_attribution_test_chat(chat) {
            return self.scan_attribution_test_page(chat, actor, destination, after).await;
        }
        match self.scan_sweep_roster(chat, actor, destination, &mut after).await {
            Ok(Some(report)) => self.send_sweep_report(chat, actor, destination, &report).await,
            Ok(None) => Ok(()),
            Err(error) => {
                tracing::warn!(%error, "member sweep interrupted");
                if let HandlerError::Telegram(TgError {
                    code: 429,
                    retry_after: Some(seconds),
                    ..
                }) = error
                {
                    let delay = Duration::from_secs(seconds);
                    // Do not send early or tie up the only scan slot indefinitely.
                    if delay > MAX_SWEEP_WAIT {
                        return Ok(());
                    }
                    sleep(delay).await;
                }
                if self.sweep_scan_access(chat, actor, destination).await {
                    let notice = format!("{}\n/sweep {chat} {after}", texts::SWEEP_INTERRUPTED);
                    self.sweep_notice(destination, &notice).await?;
                }
                Ok(())
            }
        }
    }

    async fn sweep_scan_access(&self, chat: i64, actor: i64, destination: i64) -> bool {
        if !self.sweep_enabled(chat, destination) {
            return false;
        }
        let check = async || -> Result<bool, TgError> {
            // Match current_moderation_rights, using single-attempt Telegram
            // calls so a transport retry cannot hide the requested delay.
            let (member, _) = self.bot.probe_kick_member(chat, actor).await?;
            if !sweep_moderator(&member, actor) {
                return Ok(false);
            }
            let profile = self.bot.profile_chat(destination).await?;
            Ok(profile.id == destination && private_admin_chat(&profile))
        };
        // Retry a transient failure once, never a confirmed denial or a public chat.
        let delay = match timeout(ROLE_TIMEOUT, check()).await {
            Ok(Ok(allowed)) => return allowed,
            Ok(Err(error)) if matches!(error.code, 0 | 408 | 429 | 500..=599) => error.retry_after.unwrap_or(1),
            Err(_) => 1,
            _ => return false,
        };
        let delay = Duration::from_secs(delay);
        if delay > MAX_SWEEP_WAIT {
            return false;
        }
        sleep(delay).await;
        matches!(timeout(ROLE_TIMEOUT, check()).await, Ok(Ok(true)))
    }

    async fn scan_sweep_roster(
        &self,
        chat: i64,
        actor: i64,
        destination: i64,
        after: &mut i64,
    ) -> Result<Option<SweepReport>, HandlerError> {
        let upper = self.db.sweep_roster_upper_bound(chat).await?;
        let now = self.clock.unix_seconds();
        let repeated = self
            .db
            .sweep_repeat_rejections(
                chat,
                now.saturating_sub(self.settings.learner_lookback_days * learner_features::DAY),
                now,
            )
            .await?;
        // Share a single local sample across every page of this source scan.
        let feedback = if upper > *after
            && self.settings.learner_profile_signals
            && feedback::enabled(&self.settings, chat)
            && matches!(self.db.feedback_paused().await, Ok(false))
        {
            match self.db.feedback_samples(chat, now).await {
                Ok(samples) if !samples.is_empty() => Some(feedback::Model::learn(&samples)),
                Ok(_) => None,
                Err(_) => {
                    tracing::warn!("sweep feedback unavailable, keeping the original order");
                    None
                }
            }
        } else {
            None
        };
        let history = SweepHistory { repeated, feedback };
        let mut report = SweepReport::default();
        let mut next_card = Instant::now();
        let mut skipped_access_check = false;
        loop {
            let now = self.clock.unix_seconds();
            let page = self.db.sweep_roster_page(chat, *after, PAGE, now, upper).await?;
            if page.next_after.is_some_and(|next| next <= *after || next > upper) {
                return Err(TgError::new(0, "invalid sweep cursor").into());
            }
            if report.examined == 0 && page.next_after.is_some() {
                self.sweep_notice(destination, texts::SWEEP_STARTED).await?;
                next_card = Instant::now() + CARD_INTERVAL;
            }
            // After any skipped local-only pages, renew access before looking up members.
            if skipped_access_check && !page.rows.is_empty() && !self.sweep_scan_access(chat, actor, destination).await
            {
                return Ok(None);
            }
            skipped_access_check = report.examined != 0 && page.rows.is_empty();
            report.examined += page.examined;
            let candidates = self
                .sweep_candidates(chat, actor, now, page.rows, &history, &mut report.incomplete)
                .await?;
            // The report itself rechecks access on a final page without a card.
            if candidates.is_empty() && page.next_after.is_none() {
                break;
            }
            if !candidates.is_empty() && next_card > Instant::now() {
                sleep_until(next_card).await;
            }
            if !skipped_access_check && !self.sweep_scan_access(chat, actor, destination).await {
                return Ok(None);
            }
            if !candidates.is_empty() {
                self.send_sweep_page(chat, actor, destination, candidates, &mut report)
                    .await?;
                let interval = if page.next_after.is_none() && report.examined == page.examined {
                    Duration::from_secs(1)
                } else {
                    CARD_INTERVAL
                };
                next_card = Instant::now() + interval;
            }
            // Only advance past a page once any proposed card has been bound.
            let Some(next) = page.next_after else { break };
            *after = next;
        }
        if next_card > Instant::now() {
            sleep_until(next_card).await;
        }
        Ok(Some(report))
    }

    async fn sweep_candidates(
        &self,
        chat: i64,
        actor: i64,
        now: i64,
        rows: Vec<SweepRosterRow>,
        history: &SweepHistory,
        incomplete: &mut usize,
    ) -> Result<Vec<SweepCandidate>, HandlerError> {
        let inspect = async |row: Option<&SweepRosterRow>| -> Result<_, HandlerError> {
            let Some(row) = row.filter(|row| row.user_id != actor) else {
                return Ok((None, false));
            };
            let user = row.user_id;
            // Use the single-attempt getChatMember path so an HTTP retry delay
            // cannot turn a flood limit into a per-member timeout.
            let lookup = timeout(SWEEP_LOOKUP_TIMEOUT, self.bot.probe_kick_member(chat, user)).await;
            let Some((member, _)) = sweep_lookup(lookup)? else {
                return Ok((None, true));
            };
            if !ordinary_probe_member(&member, user) {
                return Ok((None, false));
            }
            let (profile, photos) = tokio::try_join!(
                async { sweep_lookup(timeout(SWEEP_LOOKUP_TIMEOUT, self.bot.profile_chat(user)).await) },
                async { sweep_lookup(timeout(SWEEP_LOOKUP_TIMEOUT, self.bot.profile_photos(user)).await) },
            )?;
            let profile = profile.filter(|profile| profile.id == user && profile.kind == "private");
            let partial = profile.is_none() || photos.is_none();
            let mut facts =
                learner_features::sweep_profile(&self.db, chat, &member.user, now, profile.as_ref(), photos.as_ref())
                    .await;
            let avatar_match = match &facts.avatar {
                Some(hash) => Some(self.db.sweep_avatar_match(chat, user, hash, now).await?),
                None => None,
            };
            let mut signals = row.signals;
            signals.repeat_rejection = history.repeated.contains(&user);
            signals.apply_identity(&Identity::from(&member.user));
            signals.apply_profile(&facts, avatar_match);
            let Some(score) = signals.score() else {
                return Ok((None, partial));
            };
            // Neither tie-breaker changes eligibility, the score or the recorded reasons.
            let points = if let Some(model) = &history.feedback {
                if facts.status_rule.is_none()
                    && let Some(profile) = &profile
                {
                    facts.status_rule =
                        learner_features::emoji::status_rule(&self.db, &self.settings, chat, user, profile, now).await;
                }
                let observed = feedback::profile_signals(&member.user, &facts, avatar_match);
                model.assess(user, observed).points
            } else {
                0
            };
            let avatar_hint = crate::avatar::sweep_hint(
                &self.db,
                self.moderation.profile_queue.as_deref(),
                chat,
                user,
                now,
                photos.as_ref(),
            )
            .await;
            let candidate = SweepCandidate {
                user_id: user,
                name: super::targets::full_name(&member.user),
                username: None,
                joined_at: row.joined_at,
                generation: row.generation,
                score: score.score,
                reasons: score.flags,
                avatar_hint,
                nomination: None,
            };
            Ok((Some((candidate, points)), partial))
        };
        let mut candidates = Vec::new();
        for group in rows.chunks(3) {
            // Start in roster order. A flood limit cancels pending lookups in
            // this group and prevents starting further members on this page.
            let (first, second, third) = tokio::try_join!(
                biased;
                inspect(group.first()),
                inspect(group.get(1)),
                inspect(group.get(2)),
            )?;
            for (candidate, partial) in [first, second, third] {
                *incomplete += usize::from(partial);
                candidates.extend(candidate);
            }
        }
        // A pause during a long scan also takes effect on the next unbound page.
        let use_feedback =
            history.feedback.is_some() && candidates.len() > 1 && matches!(self.db.feedback_paused().await, Ok(false));
        candidates
            .sort_unstable_by_key(|(candidate, points)| sweep_order(candidate, if use_feedback { *points } else { 0 }));
        Ok(candidates.into_iter().map(|(candidate, _)| candidate).collect())
    }

    async fn send_sweep_page(
        &self,
        chat: i64,
        actor: i64,
        destination: i64,
        candidates: Vec<SweepCandidate>,
        report: &mut SweepReport,
    ) -> HandlerResult {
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
            return Ok(());
        }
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
                true,
            )
            .await?;
        if sent.chat.id != destination
            || !self
                .db
                .anchor_sweep(batch.id, destination, sent.message_id, self.clock.unix_seconds())
                .await?
        {
            return Err(TgError::new(0, "sweep card binding not confirmed").into());
        }
        report.add_card(&batch, sent.message_id);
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
        let page = self.db.sweep_roster_page(chat, after, PAGE, now, i64::MAX).await?;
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
        let Some(message) = accessible_callback_message(query) else {
            return self.answer_sweep(query, STALE).await;
        };
        if query.from.is_bot || actor <= 0 || self.settings.admin_chat_id != Some(message.chat.id) {
            return self.answer_sweep(query, STALE).await;
        }
        if let Some(source) = data.strip_prefix("sw:source:") {
            return self.on_sweep_source(query, message, source).await;
        }
        let Some((id, version, nominated, choice)) = card::parse(data) else {
            return self.answer_sweep(query, STALE).await;
        };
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

fn sweep_order(candidate: &SweepCandidate, feedback: i16) -> (Reverse<u8>, Reverse<i16>, Reverse<i16>, i64) {
    let weight = candidate.avatar_hint.as_ref().map_or(0, |hint| hint.0);
    (
        Reverse(candidate.score),
        Reverse(feedback),
        Reverse(weight),
        candidate.user_id,
    )
}

fn sweep_moderator(member: &ChatMember, actor: i64) -> bool {
    member.user.id == actor
        && (member.status == "creator" || (member.status == "administrator" && member.can_restrict_members))
}

// Missing evidence affects one member. A flood limit applies to the scan.
fn sweep_lookup<T>(lookup: Result<Result<T, TgError>, tokio::time::error::Elapsed>) -> Result<Option<T>, TgError> {
    match lookup {
        Ok(Ok(value)) => Ok(Some(value)),
        Ok(Err(error)) if error.code == 429 => Err(error),
        _ => Ok(None),
    }
}
