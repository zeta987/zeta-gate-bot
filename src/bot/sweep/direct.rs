//! Permanent bans requested by replying to the original, bound sweep card.

use super::{Dispatcher, HandlerResult, Message, ROLE_TIMEOUT, SweepBatch, SweepCallback, texts, timeout};
use crate::bot::commands::{CentralKick, central_fresh};
use crate::bot::targets::explicit_reply;
use crate::db::sweep_state::SweepTargetResult;

// Match the labels rendered on this batch, never user IDs or the numbering
// on a different page. Nominations need not be consecutive or start at one.
fn requested_positions(batch: &SweepBatch, args: &str) -> Option<Vec<usize>> {
    let tier = batch.entries.first()?.candidate.nomination.map(|(tier, _)| tier);
    if batch
        .entries
        .iter()
        .any(|entry| entry.candidate.nomination.map(|(tier, _)| tier) != tier)
    {
        return None;
    }
    let mut positions = Vec::new();
    for token in args.split_whitespace() {
        let digits = match tier {
            Some(prefix @ ('A' | 'B')) => token.strip_prefix(prefix)?,
            Some(_) => return None,
            None => token,
        };
        if digits.starts_with('0') || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let ordinal = digits.parse::<u8>().ok()?;
        let index = match tier {
            Some(tier) => batch
                .entries
                .iter()
                .position(|entry| entry.candidate.nomination == Some((tier, ordinal)))?,
            None => usize::from(ordinal).checked_sub(1)?,
        };
        let entry = batch.entries.get(index)?;
        if entry.attempted || entry.result.is_some() || positions.contains(&index) {
            return None;
        }
        positions.push(index);
    }
    (!positions.is_empty()).then_some(positions)
}

impl Dispatcher {
    /// Called under the source member lock after Telegram confirms a standalone ban.
    pub(in crate::bot) async fn sync_kicked_sweeps(&self, source: i64, user: i64) {
        let Some(admin) = self.settings.admin_chat_id else {
            return;
        };
        let cards = match self
            .db
            .resolve_kicked_sweeps(admin, source, user, self.clock.unix_seconds())
            .await
        {
            Ok(cards) if cards.is_empty() => return,
            Ok(cards) => cards,
            Err(error) => {
                tracing::warn!(%error, "could not update sweep entries after a confirmed ban");
                return;
            }
        };
        let task = self.clone();
        tokio::spawn(async move {
            let (title, username) = texts::CardIdentity::resolve_chat(&task.db, &task.bot, source).await;
            for (id, actor) in cards {
                if let Ok(Some(batch)) = task.db.sweep_status(id, actor, admin).await
                    && batch.source_chat_id == source
                    && task.sweep_access(&batch).await
                    && let Err(error) = task.render_sweep(&batch, &title, username.as_deref()).await
                {
                    tracing::warn!(%error, "could not refresh the sweep card after a confirmed ban");
                }
            }
        });
    }

    // The central command handler has already authenticated the review owner
    // and rejected forwarded commands and cards.
    pub(in crate::bot) async fn cmd_sweep_kick(&self, message: &Message, args: &str, actor: i64) -> HandlerResult {
        let admin = message.chat.id;
        let reply = |text| self.send_to_message(message, text, None, true);
        let Some(card) = explicit_reply(message).filter(|card| card.chat.id == admin && card.message_id > 0) else {
            reply(texts::CENTRAL_KICK_USAGE).await?;
            return Ok(());
        };
        let fresh = || central_fresh(message, self.clock.unix_seconds());
        let Some(batch) = self
            .db
            .sweep_by_card(admin, card.message_id, actor, self.clock.unix_seconds())
            .await?
        else {
            reply(texts::CENTRAL_KICK_DENIED).await?;
            return Ok(());
        };
        let Some(positions) = requested_positions(&batch, args) else {
            reply(texts::CENTRAL_KICK_USAGE).await?;
            return Ok(());
        };
        let source = batch.source_chat_id;
        if !fresh()
            || !self.settings.allowed_chat_ids.contains(&source)
            || self.settings.is_profile_attribution_test_chat(source)
            || !self.sweep_access(&batch).await
            || !timeout(ROLE_TIMEOUT, self.has_current_moderation_rights(source, self.bot.id))
                .await
                .unwrap_or(false)
        {
            reply(texts::CENTRAL_KICK_DENIED).await?;
            return Ok(());
        }
        // Nothing is claimed or banned until the entire request is valid.
        let mut users = Vec::with_capacity(positions.len());
        for &position in &positions {
            let candidate = &batch.entries[position].candidate;
            let user = candidate.user_id;
            if user <= 0
                || user == actor
                || user == self.bot.id
                || !fresh()
                || !self
                    .sweep_target_is_current(batch.id, source, batch.created_at, candidate)
                    .await
                || !matches!(self.sweep_member(source, actor, user).await, Ok(Some(_)))
            {
                reply(texts::CENTRAL_KICK_DENIED).await?;
                return Ok(());
            }
            users.push(user);
        }
        let callback = SweepCallback {
            id: batch.id,
            actor_id: actor,
            card_chat_id: admin,
            card_message_id: card.message_id,
            version: batch.version,
        };
        let command = message.message_id;
        if !fresh()
            || !self
                .db
                .claim_central_sweep(callback, command, source, &users, self.clock.unix_seconds())
                .await?
        {
            reply(texts::CENTRAL_KICK_DENIED).await?;
            return Ok(());
        }
        let (mut success, mut skipped, mut uncertain) = (0, 0, 0);
        for position in positions {
            let candidate = &batch.entries[position].candidate;
            let user = candidate.user_id;
            let guard = if fresh() {
                Some(self.verifier.user_lock(source, user).await)
            } else {
                None
            };
            let result = if guard.is_none()
                || !fresh()
                || !self
                    .sweep_target_is_current(batch.id, source, batch.created_at, candidate)
                    .await
            {
                SweepTargetResult::Skipped
            } else {
                // The shared action awaits this check after its live role and
                // membership lookups, immediately before sending the ban.
                let current = self.sweep_target_is_current(batch.id, source, batch.created_at, candidate);
                match self
                    .central_kick_locked(message, actor, source, user, None, current)
                    .await
                {
                    CentralKick::Banned(_) => SweepTargetResult::Succeeded,
                    CentralKick::Rejected => SweepTargetResult::Skipped,
                    CentralKick::Uncertain => SweepTargetResult::Uncertain,
                }
            };
            let saved = self
                .db
                .finish_central_sweep(callback, command, user, result, self.clock.unix_seconds())
                .await?;
            match (saved, result) {
                (true, SweepTargetResult::Succeeded) => success += 1,
                (true, SweepTargetResult::Skipped) => skipped += 1,
                _ => uncertain += 1,
            }
        }
        if !self.sweep_access(&batch).await {
            return Ok(());
        }
        let (title, username) = texts::CardIdentity::resolve_chat(&self.db, &self.bot, source).await;
        if let Some(updated) = self.db.sweep_status(batch.id, actor, admin).await?
            && updated.card_message_id == Some(card.message_id)
            && updated.source_chat_id == source
        {
            if self.render_sweep(&updated, &title, username.as_deref()).await.is_err() {
                tracing::warn!("could not refresh the sweep card after a review command");
            }
            self.send_to_message(
                message,
                &texts::central_batch_result(source, success, skipped, uncertain),
                None,
                true,
            )
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sweep_state::{SweepCandidate, SweepEntry, SweepState};

    fn card(nominations: &[Option<(char, u8)>]) -> SweepBatch {
        SweepBatch {
            id: 1,
            source_chat_id: -100111,
            actor_id: 7,
            card_chat_id: -100999,
            card_message_id: Some(10),
            created_at: 100,
            expires_at: i64::MAX,
            version: 1,
            state: SweepState::Open,
            entries: nominations
                .iter()
                .enumerate()
                .map(|(i, &nomination)| SweepEntry {
                    candidate: SweepCandidate {
                        user_id: 42 + i as i64,
                        name: String::new(),
                        username: None,
                        joined_at: None,
                        generation: 0,
                        score: 1,
                        reasons: 0,
                        avatar_hint: None,
                        nomination,
                    },
                    selected: false,
                    action: None,
                    attempted: false,
                    result: None,
                })
                .collect(),
        }
    }

    #[test]
    fn ordinary_numbers_use_the_original_row_including_already_processed_rows() {
        let mut batch = card(&[None, None, None]);
        batch.entries[0].result = Some(SweepTargetResult::Skipped);
        assert_eq!(requested_positions(&batch, "3  2"), Some(vec![2, 1]));
        for bad in [
            "", "2 1", "2 4", "2 2", "2 A3", "2,3", "2 +3", "2 03", "2 ３", "2 0", "42",
        ] {
            assert!(requested_positions(&batch, bad).is_none(), "{bad}");
        }
        batch.entries[1].attempted = true;
        assert_eq!(requested_positions(&batch, "3 2"), None);
    }

    #[test]
    fn nominated_labels_use_stored_tier_and_ordinal_and_reject_the_whole_mixed_request() {
        let batch = card(&[Some(('A', 8)), Some(('A', 2)), Some(('A', 255))]);
        assert_eq!(requested_positions(&batch, "A2 A255"), Some(vec![1, 2]));
        assert_eq!(requested_positions(&card(&[Some(('B', 3))]), "B3"), Some(vec![0]));
        for bad in [
            "A8 A1", "A8 2", "A8 B2", "B8", "A2 A2", "A8 A02", "A0", "A", "A256", "A-2",
        ] {
            assert_eq!(requested_positions(&batch, bad), None, "{bad}");
        }
        for corrupt in [card(&[Some(('A', 2)), None]), card(&[Some(('A', 2)), Some(('B', 3))])] {
            assert_eq!(requested_positions(&corrupt, "A2"), None);
        }
    }
}
