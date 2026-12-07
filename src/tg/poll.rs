//! Long polling with concurrent update handlers.

use std::{future::Future, sync::Arc, time::Duration};

use serde_json::Value;
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::task::{JoinError, JoinSet};

use super::{
    Bot, TgError,
    http::MAX_RETRY_AFTER_SECONDS,
    update::{Update, UpdateKind},
};

const MAX_HANDLERS: usize = 64;

#[derive(Debug, Default)]
pub struct Poller {
    offset: i64,
}

impl Poller {
    pub async fn poll_once<F, Fut>(&mut self, bot: &Bot, timeout: u64, mut handle: F) -> Result<(), TgError>
    where
        F: FnMut(Update) -> Fut,
        Fut: Future<Output = ()>,
    {
        let raw = bot.get_updates(self.offset, timeout).await?;
        for value in raw {
            handle(self.accept(value)).await;
        }
        Ok(())
    }

    fn accept(&mut self, value: Value) -> Update {
        let update = Update::from_raw(value);
        if let Some(id) = update.update_id {
            // Telegram can restart the update ID sequence at a lower value after a long idle period.
            self.offset = id.saturating_add(1);
        }
        update
    }
}

/// Stop fetching on shutdown, then give already fetched updates time to finish.
pub async fn run<F, Fut>(bot: &Bot, timeout: u64, shutdown: watch::Receiver<bool>, handle: F)
where
    F: Fn(Update) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    run_with_startup_barrier(bot, timeout, shutdown, None, handle).await;
}

pub(crate) async fn run_with_startup_barrier<F, Fut>(
    bot: &Bot,
    timeout: u64,
    mut shutdown: watch::Receiver<bool>,
    mut first_batch_ready: Option<oneshot::Sender<()>>,
    handle: F,
) where
    F: Fn(Update) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut poller = Poller::default();
    let mut workers = JoinSet::new();
    let slots = Arc::new(Semaphore::new(MAX_HANDLERS));
    // Ordinary handlers leave one slot available for time-sensitive join requests.
    let ordinary = Arc::new(Semaphore::new(MAX_HANDLERS - 1));
    let mut backoff = 1;
    'polling: loop {
        let request = bot.get_updates(poller.offset, timeout);
        tokio::pin!(request);
        let result = loop {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => break 'polling,
                result = &mut request => break result,
                Some(joined) = workers.join_next(), if !workers.is_empty() => report_worker(joined),
            }
        };
        match result {
            Ok(batch) => {
                backoff = 1;
                for value in batch {
                    let update = poller.accept(value);
                    let slots = Arc::clone(&slots);
                    let ordinary = Arc::clone(&ordinary);
                    let handle = handle.clone();
                    workers.spawn(async move {
                        let _ordinary_slot = if matches!(update.kind, UpdateKind::ChatJoinRequest(_)) {
                            None
                        } else {
                            Some(ordinary.acquire().await.expect("handler semaphore stays open"))
                        };
                        let _slot = slots.acquire().await.expect("handler semaphore stays open");
                        handle(update).await;
                    });
                }
                if let Some(ready) = first_batch_ready.take() {
                    // Let updates queued during downtime invalidate stale work before the sweeper starts.
                    while let Some(joined) = tokio::select! {
                        biased;
                        _ = shutdown.wait_for(|stop| *stop) => break 'polling,
                        joined = workers.join_next() => joined,
                    } {
                        if joined.is_err() {
                            report_worker(joined);
                            return;
                        }
                    }
                    let _ = ready.send(());
                }
                while let Some(joined) = workers.try_join_next() {
                    report_worker(joined);
                }
                tokio::task::yield_now().await;
            }
            Err(error) => {
                let seconds = error
                    .retry_after
                    .filter(|&seconds| seconds <= MAX_RETRY_AFTER_SECONDS)
                    .unwrap_or(backoff)
                    .max(1);
                tracing::warn!(code = error.code, seconds, "Telegram polling failed");
                tokio::select! {
                    _ = shutdown.wait_for(|stop| *stop) => break,
                    _ = tokio::time::sleep(Duration::from_secs(seconds)) => {}
                }
                backoff = (backoff * 2).min(5);
            }
        }
    }
    while let Some(joined) = workers.join_next().await {
        report_worker(joined);
    }
}

fn report_worker(joined: Result<(), JoinError>) {
    if let Err(error) = joined {
        tracing::warn!(%error, "Telegram handler task stopped");
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;

    use serde_json::json;
    use tokio::sync::{Notify, mpsc};
    use tokio::time::timeout;

    use super::*;
    use crate::tg::testing::FakeTelegram;

    #[tokio::test(start_paused = true)]
    async fn startup_barrier_waits_for_all_handlers_and_preserves_the_offset() {
        let api = Arc::new(FakeTelegram::default());
        api.push_result("getUpdates", Ok(json!([{"update_id":1}, {"update_id":2}])));
        api.push_result("getUpdates", Ok(json!([{"update_id":3}])));
        api.push_result("getUpdates", Err(TgError::new(503, "end of fixture")));
        let bot = Bot::new(api.clone(), 5, "ExampleBot");
        let (stop, shutdown) = watch::channel(false);
        let (first_batch_ready, mut first_batch) = oneshot::channel();
        let (entered, mut events) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let worker_release = release.clone();
        let polling = tokio::spawn(async move {
            run_with_startup_barrier(&bot, 10, shutdown, Some(first_batch_ready), move |update| {
                let id = update.update_id.unwrap();
                let entered = entered.clone();
                let release = worker_release.clone();
                async move {
                    entered.send(id).unwrap();
                    if id == 2 {
                        release.notified().await;
                    }
                }
            })
            .await;
        });

        let mut ids = [
            timeout(Duration::from_secs(1), events.recv()).await.unwrap().unwrap(),
            timeout(Duration::from_secs(1), events.recv()).await.unwrap().unwrap(),
        ];
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
        assert!(timeout(Duration::from_millis(100), &mut first_batch).await.is_err());
        release.notify_one();
        timeout(Duration::from_secs(1), first_batch).await.unwrap().unwrap();
        assert_eq!(timeout(Duration::from_secs(1), events.recv()).await.unwrap(), Some(3));
        assert_eq!(api.calls()[1].1["offset"], 3);
        stop.send(true).unwrap();
        polling.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn startup_barrier_ignores_poll_failure_and_releases_for_empty_success() {
        let api = Arc::new(FakeTelegram::default());
        api.push_result("getUpdates", Err(TgError::new(503, "transient polling failure")));
        api.push_result("getUpdates", Ok(json!([])));
        api.push_result("getUpdates", Err(TgError::new(503, "end of fixture")));
        let bot = Bot::new(api.clone(), 5, "ExampleBot");
        let (stop, shutdown) = watch::channel(false);
        let (first_batch_ready, mut first_batch) = oneshot::channel();
        let polling = tokio::spawn(async move {
            run_with_startup_barrier(&bot, 10, shutdown, Some(first_batch_ready), |_| ready(())).await;
        });

        assert!(timeout(Duration::from_millis(100), &mut first_batch).await.is_err());
        assert_eq!(api.calls().len(), 1);
        timeout(Duration::from_secs(2), first_batch).await.unwrap().unwrap();
        stop.send(true).unwrap();
        polling.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_closes_startup_barrier_before_draining_handlers() {
        let api = Arc::new(FakeTelegram::default());
        api.push_result("getUpdates", Ok(json!([{"update_id":1}])));
        let bot = Bot::new(api, 5, "ExampleBot");
        let (stop, shutdown) = watch::channel(false);
        let (first_batch_ready, first_batch) = oneshot::channel();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let worker_entered = entered.clone();
        let worker_release = release.clone();
        let polling = tokio::spawn(async move {
            run_with_startup_barrier(&bot, 10, shutdown, Some(first_batch_ready), move |_| {
                let entered = worker_entered.clone();
                let release = worker_release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                }
            })
            .await;
        });

        timeout(Duration::from_secs(1), entered.notified()).await.unwrap();
        stop.send(true).unwrap();
        assert!(timeout(Duration::from_secs(1), first_batch).await.unwrap().is_err());
        assert!(!polling.is_finished());
        release.notify_one();
        polling.await.unwrap();
    }
}
