//! Delayed cleanup only. Immediate moderation calls do not use these queues.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::{Instant, sleep, sleep_until};

use super::{Bot, Verifier};

const RETRY_BUDGET: Duration = Duration::from_secs(600);
const MAX_ATTEMPTS: u32 = 4;

// Keep the start and duration separate. Adding an untrusted retry_after to
// an Instant can overflow, even when no individual batch can wait that long.
pub(super) type ChatSlot = Arc<Mutex<Option<(Instant, Duration)>>>;

fn remaining(cooldown: Option<(Instant, Duration)>) -> Duration {
    cooldown.map_or(Duration::ZERO, |(start, wait)| wait.saturating_sub(start.elapsed()))
}

impl Verifier {
    pub fn delete_later(&self, chat_id: i64, message_ids: Vec<i64>, delay_secs: u64) {
        if message_ids.is_empty() {
            return;
        }
        let Some(due) = Instant::now().checked_add(Duration::from_secs(delay_secs)) else {
            tracing::warn!(
                what = "delete_later",
                chat_id,
                ?message_ids,
                delay_secs,
                "invalid deletion deadline"
            );
            return;
        };
        let slot = {
            let mut chats = self.delayed_deletes.lock().expect("delayed delete map poisoned");
            // A finished batch may have received a final 429. Preserve its
            // cooldown even when there are no tasks left for this chat.
            chats.retain(|_, slot| Arc::get_mut(slot).is_none_or(|lock| !remaining(*lock.get_mut()).is_zero()));
            Arc::clone(chats.entry(chat_id).or_default())
        };
        let bot = self.bot.clone();
        let mut background = self.background.lock().expect("background tasks lock poisoned");
        background.retain(|task| !task.is_finished());
        background.push(tokio::spawn(async move {
            sleep_until(due).await;
            for batch in message_ids.chunks(100) {
                delete_batch(&bot, chat_id, batch, due, &slot).await;
            }
        }));
    }
}

async fn delete_batch(bot: &Bot, chat_id: i64, message_ids: &[i64], due: Instant, slot: &ChatSlot) {
    let what = "delete_later";
    for attempt in 1..=MAX_ATTEMPTS {
        let mut cooldown = slot.lock().await;
        let pause = remaining(*cooldown);
        if pause > RETRY_BUDGET.saturating_sub(due.elapsed()) {
            tracing::warn!(
                what,
                chat_id,
                ?message_ids,
                attempt,
                code = 429,
                wait_secs = pause.as_secs(),
                "chat cooldown exceeds deletion budget"
            );
            return;
        }
        if !pause.is_zero() {
            sleep(pause).await;
        }
        if due.elapsed() > RETRY_BUDGET {
            tracing::warn!(what, chat_id, ?message_ids, attempt, "deletion budget exhausted");
            return;
        }
        let error = match bot.delete_messages(chat_id, message_ids).await {
            Ok(true) => {
                if attempt > 1 {
                    tracing::info!(
                        what,
                        chat_id,
                        ?message_ids,
                        attempt,
                        "Telegram accepted deletion on retry"
                    );
                }
                return;
            }
            Ok(false) => {
                tracing::warn!(what, chat_id, ?message_ids, attempt, "Telegram declined deletion");
                return;
            }
            Err(error) => error,
        };
        let code = error.code;
        if !matches!(code, 0 | 429 | 500..=599) {
            tracing::warn!(what, chat_id, ?message_ids, attempt, code, "permanent deletion failure");
            return;
        }
        let wait_secs = error
            .retry_after
            .filter(|&seconds| seconds > 0)
            .unwrap_or(1 << (attempt - 1).min(2));
        let delay = Duration::from_secs(wait_secs);
        if code == 429 {
            *cooldown = Some((Instant::now(), delay));
        }
        drop(cooldown);
        if attempt == MAX_ATTEMPTS || delay > RETRY_BUDGET.saturating_sub(due.elapsed()) {
            tracing::warn!(
                what,
                chat_id,
                ?message_ids,
                attempt,
                code,
                wait_secs,
                "stopped retrying deletion"
            );
            return;
        }
        tracing::warn!(
            what,
            chat_id,
            ?message_ids,
            attempt,
            code,
            wait_secs,
            "retrying deletion"
        );
        sleep(delay).await;
    }
}
