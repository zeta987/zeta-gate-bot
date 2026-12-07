use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::{Instant, MissedTickBehavior, interval_at};

const KEY_WINDOW: Duration = Duration::from_secs(60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
const GLOBAL_WINDOW: Duration = Duration::from_secs(1);

const SESSION_PER_MINUTE: u32 = 20;
const COMPLETE_PER_MINUTE: u32 = 20;
const STATE_PER_MINUTE: u32 = 30;
const REVIEW_PER_MINUTE: u32 = 5;
const CAP_PER_MINUTE: u32 = 60;

// The route ceilings are a process safety bound at ten times the previous rates. Challenge and
// redeem each have a global budget and share one keyed IP budget.
const GLOBAL_RPS_SCALE: u32 = 50;
pub(super) const SESSION_GLOBAL_RPS: u32 = SESSION_PER_MINUTE * GLOBAL_RPS_SCALE;
pub(super) const COMPLETE_GLOBAL_RPS: u32 = COMPLETE_PER_MINUTE * GLOBAL_RPS_SCALE;
pub(super) const STATE_GLOBAL_RPS: u32 = STATE_PER_MINUTE * GLOBAL_RPS_SCALE;
pub(super) const REVIEW_GLOBAL_RPS: u32 = REVIEW_PER_MINUTE * GLOBAL_RPS_SCALE;
pub(super) const CAP_GLOBAL_RPS: u32 = CAP_PER_MINUTE * GLOBAL_RPS_SCALE;

#[derive(Clone, Copy)]
pub(super) enum Route {
    Session,
    Complete,
    State,
    Review,
    CapChallenge,
    CapRedeem,
}

impl Route {
    const COUNT: usize = Self::CapRedeem as usize + 1;

    fn global_rps(self) -> u32 {
        match self {
            Self::Session => SESSION_GLOBAL_RPS,
            Self::Complete => COMPLETE_GLOBAL_RPS,
            Self::State => STATE_GLOBAL_RPS,
            Self::Review => REVIEW_GLOBAL_RPS,
            Self::CapChallenge | Self::CapRedeem => CAP_GLOBAL_RPS,
        }
    }

    fn ip_scope(self) -> Scope {
        match self {
            Self::Session => Scope::SessionIp,
            Self::Complete => Scope::CompleteIp,
            Self::State => Scope::StateIp,
            Self::Review => Scope::ReviewIp,
            Self::CapChallenge | Self::CapRedeem => Scope::CapIp,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Scope {
    SessionIp,
    CompleteIp,
    StateIp,
    ReviewIp,
    CapIp,
    CompleteSession,
}

impl Scope {
    fn limit(self) -> u32 {
        match self {
            Self::SessionIp => SESSION_PER_MINUTE,
            Self::CompleteIp | Self::CompleteSession => COMPLETE_PER_MINUTE,
            Self::StateIp => STATE_PER_MINUTE,
            Self::ReviewIp => REVIEW_PER_MINUTE,
            Self::CapIp => CAP_PER_MINUTE,
        }
    }
}

#[derive(Clone, Copy)]
struct Window {
    ends_at: Instant,
    hits: u32,
}

impl Window {
    fn first(now: Instant, length: Duration) -> Self {
        Self {
            ends_at: now + length,
            hits: 1,
        }
    }

    fn eligible(&self, now: Instant, limit: u32) -> bool {
        now >= self.ends_at || self.hits < limit
    }

    fn charge(&mut self, now: Instant, length: Duration) {
        if now >= self.ends_at {
            *self = Self::first(now, length);
        } else {
            self.hits += 1;
        }
    }
}

type Key = (Scope, Arc<str>);
type Expiry = (Instant, u64);

struct KeyWindow {
    window: Window,
    insertion: u64,
}

#[derive(Default)]
struct Windows {
    keyed: HashMap<Key, KeyWindow>,
    // Deadlines increase with insertion time, and simultaneous deadlines are ordered by insertion.
    // Replacing a window removes its previous index entry, keeping one entry per tracked key.
    expirations: BTreeMap<Expiry, Key>,
    next_insertion: u64,
    global: [Option<Window>; Route::COUNT],
}

impl Windows {
    fn key_eligible(&self, key: &Key, now: Instant) -> bool {
        self.keyed
            .get(key)
            .is_none_or(|current| current.window.eligible(now, key.0.limit()))
    }

    fn global_eligible(&self, route: Route, now: Instant) -> bool {
        self.global[route as usize].is_none_or(|window| window.eligible(now, route.global_rps()))
    }

    fn charge_global(&mut self, route: Route, now: Instant) {
        let slot = &mut self.global[route as usize];
        if let Some(window) = slot {
            window.charge(now, GLOBAL_WINDOW);
        } else {
            *slot = Some(Window::first(now, GLOBAL_WINDOW));
        }
    }

    fn charge_key(&mut self, key: Key, now: Instant, max_keys: usize) {
        if let Some(current) = self.keyed.get_mut(&key) {
            if now < current.window.ends_at {
                current.window.charge(now, KEY_WINDOW);
                return;
            }
            self.expirations.remove(&(current.window.ends_at, current.insertion));
        } else if self.keyed.len() >= max_keys && !self.evict_oldest_expired(now) {
            // At capacity, an untracked key is subject to the route-wide limit only.
            return;
        }
        let window = Window::first(now, KEY_WINDOW);
        let insertion = self.next_insertion;
        self.next_insertion = self.next_insertion.wrapping_add(1);
        self.expirations.insert((window.ends_at, insertion), key.clone());
        self.keyed.insert(key, KeyWindow { window, insertion });
    }

    fn evict_oldest_expired(&mut self, now: Instant) -> bool {
        if self
            .expirations
            .first_key_value()
            .is_none_or(|((ends_at, _), _)| now < *ends_at)
        {
            return false;
        }
        let (_, key) = self.expirations.pop_first().expect("oldest limiter entry exists");
        self.keyed.remove(&key);
        true
    }

    #[cfg(test)]
    fn allow_key(&mut self, scope: Scope, key: &str, now: Instant, max_keys: usize) -> bool {
        let key = (scope, key.into());
        if !self.key_eligible(&key, now) {
            return false;
        }
        self.charge_key(key, now, max_keys);
        true
    }
}

pub(crate) struct RateLimiter {
    max_keys: usize,
    windows: Mutex<Windows>,
}

impl RateLimiter {
    pub(crate) fn new(max_keys: usize) -> Self {
        Self {
            max_keys,
            windows: Mutex::default(),
        }
    }

    /// Charge both route and IP only when both have capacity.
    pub(super) fn allow(&self, route: Route, bucket: &str) -> bool {
        self.allow_route(route, bucket, None)
    }

    /// Check completion IP and route limits before making the session lookup.
    pub(super) fn allows_completion_lookup(&self, bucket: &str) -> bool {
        let windows = self.windows.lock().expect("web limiter lock poisoned");
        let now = Instant::now();
        windows.key_eligible(&(Scope::CompleteIp, bucket.into()), now) && windows.global_eligible(Route::Complete, now)
    }

    /// Charge completion IP, optional canonical session, and route limits together.
    pub(super) fn allow_completion(&self, bucket: &str, sid: Option<&str>) -> bool {
        self.allow_route(Route::Complete, bucket, sid)
    }

    fn allow_route(&self, route: Route, bucket: &str, sid: Option<&str>) -> bool {
        let mut windows = self.windows.lock().expect("web limiter lock poisoned");
        let now = Instant::now();
        let ip = (route.ip_scope(), bucket.into());
        let sid = sid.map(|sid| (Scope::CompleteSession, sid.into()));
        if !windows.key_eligible(&ip, now)
            || sid.as_ref().is_some_and(|sid| !windows.key_eligible(sid, now))
            || !windows.global_eligible(route, now)
        {
            return false;
        }
        // Keep both known dimensions tracked when a new dimension needs an expired slot.
        match sid {
            Some(sid) if windows.keyed.contains_key(&sid) => {
                windows.charge_key(sid, now, self.max_keys);
                windows.charge_key(ip, now, self.max_keys);
            }
            Some(sid) => {
                windows.charge_key(ip, now, self.max_keys);
                windows.charge_key(sid, now, self.max_keys);
            }
            None => windows.charge_key(ip, now, self.max_keys),
        }
        windows.charge_global(route, now);
        true
    }

    pub(crate) async fn run_sweeper(&self) {
        let mut tick = interval_at(Instant::now() + SWEEP_INTERVAL, SWEEP_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let mut windows = self.windows.lock().expect("web limiter lock poisoned");
            let now = Instant::now();
            while windows.evict_oldest_expired(now) {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allow_session_key(limiter: &RateLimiter, sid: &str) -> bool {
        let mut windows = limiter.windows.lock().unwrap();
        windows.allow_key(Scope::CompleteSession, sid, Instant::now(), limiter.max_keys)
    }

    #[test]
    fn remains_bounded_and_fast_after_a_quarter_million_distinct_buckets() {
        const CAP: usize = 200_000;
        const TOTAL: usize = 250_000;
        const SAMPLE: usize = 10_000;
        let limiter = RateLimiter::new(CAP);
        let allow_key = |bucket: &str| {
            limiter
                .windows
                .lock()
                .unwrap()
                .allow_key(Scope::SessionIp, bucket, Instant::now(), CAP)
        };
        for index in 0..(TOTAL - SAMPLE) {
            assert!(allow_key(&index.to_string()));
        }
        let samples: Vec<_> = ((TOTAL - SAMPLE)..TOTAL).map(|index| index.to_string()).collect();
        let start = std::time::Instant::now();
        for bucket in &samples {
            assert!(allow_key(bucket));
        }
        let average = start.elapsed() / u32::try_from(SAMPLE).unwrap();
        eprintln!("mean keyed admission over last {SAMPLE} calls at {CAP} keys: {average:?}");
        assert!(
            average < Duration::from_micros(100),
            "mean keyed admission was {average:?}"
        );
        let windows = limiter.windows.lock().unwrap();
        assert_eq!(windows.keyed.len(), CAP);
        assert_eq!(windows.expirations.len(), CAP);
    }

    #[tokio::test(start_paused = true)]
    async fn full_map_enforces_tracked_keys_and_does_not_share_an_overflow_quota() {
        let limiter = RateLimiter::new(2);
        for _ in 0..COMPLETE_PER_MINUTE {
            assert!(limiter.allow(Route::Complete, "key"));
            assert!(allow_session_key(&limiter, "key"));
        }
        assert!(!limiter.allow(Route::Complete, "key"));
        assert!(!allow_session_key(&limiter, "key"));
        for _ in 0..(COMPLETE_PER_MINUTE + 1) {
            assert!(limiter.allow(Route::Complete, "unseen-a"));
            assert!(limiter.allow(Route::Review, "unseen-b"));
            assert!(allow_session_key(&limiter, "unseen-session"));
        }
        assert_eq!(limiter.windows.lock().unwrap().keyed.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn fixed_key_windows_are_per_route_and_start_at_the_first_hit() {
        let limiter = RateLimiter::new(10);
        assert!(limiter.allow(Route::State, "bucket"));
        tokio::time::advance(KEY_WINDOW - Duration::from_secs(1)).await;
        for _ in 1..STATE_PER_MINUTE {
            assert!(limiter.allow(Route::State, "bucket"));
        }
        assert!(!limiter.allow(Route::State, "bucket"));
        assert!(limiter.allow(Route::Session, "bucket"));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(limiter.allow(Route::State, "bucket"));
    }

    #[tokio::test(start_paused = true)]
    async fn cap_actions_share_the_ip_quota_but_have_independent_global_windows() {
        let limiter = RateLimiter::new(10);
        for _ in 0..CAP_PER_MINUTE / 2 {
            assert!(limiter.allow(Route::CapChallenge, "bucket"));
            assert!(limiter.allow(Route::CapRedeem, "bucket"));
        }
        assert!(!limiter.allow(Route::CapChallenge, "bucket"));
        assert!(!limiter.allow(Route::CapRedeem, "bucket"));
        let global = RateLimiter::new(0);
        for (route, ceiling) in [
            (Route::CapChallenge, CAP_GLOBAL_RPS),
            (Route::CapRedeem, CAP_GLOBAL_RPS),
            (Route::Session, SESSION_GLOBAL_RPS),
            (Route::Complete, COMPLETE_GLOBAL_RPS),
            (Route::State, STATE_GLOBAL_RPS),
            (Route::Review, REVIEW_GLOBAL_RPS),
        ] {
            for _ in 0..ceiling {
                assert!(global.allow(route, "untracked"));
            }
            assert!(!global.allow(route, "untracked"));
        }
        tokio::time::advance(Duration::from_millis(999)).await;
        assert!(!global.allow(Route::CapChallenge, "untracked"));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(global.allow(Route::CapChallenge, "untracked"));
        assert!(global.allow(Route::CapRedeem, "untracked"));
        assert!(!limiter.allow(Route::CapChallenge, "bucket"));
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_requests_leave_the_other_quota_uncharged() {
        let limiter = RateLimiter::new(REVIEW_GLOBAL_RPS as usize);
        for _ in 0..REVIEW_PER_MINUTE {
            assert!(limiter.allow(Route::Review, "noisy"));
        }
        assert!(limiter.allow(Route::Review, "remaining"));
        for _ in 0..REVIEW_GLOBAL_RPS {
            assert!(!limiter.allow(Route::Review, "noisy"));
        }
        for index in (REVIEW_PER_MINUTE + 1)..REVIEW_GLOBAL_RPS {
            assert!(limiter.allow(Route::Review, &index.to_string()));
        }
        assert!(!limiter.allow(Route::Review, "remaining"));
        assert!(!limiter.allow(Route::Review, "unseen"));
        assert_eq!(
            limiter.windows.lock().unwrap().keyed.len(),
            2 + (REVIEW_GLOBAL_RPS - REVIEW_PER_MINUTE - 1) as usize
        );
        tokio::time::advance(GLOBAL_WINDOW).await;
        for _ in 1..REVIEW_PER_MINUTE {
            assert!(limiter.allow(Route::Review, "remaining"));
        }
        assert!(!limiter.allow(Route::Review, "remaining"));
        assert!(limiter.allow(Route::Review, "unseen"));
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_requests_from_many_saturated_buckets_leave_the_last_global_slot_open() {
        const COUNT: usize = 100_000;
        let limiter = RateLimiter::new(200_000);
        let bucket = |index| format!("2001:db8:{:x}:{:02x}00::/56", index >> 8, index & 255);
        {
            // Set up per-key state without sharing any budget across the setup calls.
            let mut windows = limiter.windows.lock().unwrap();
            let now = Instant::now();
            for index in 0..COUNT {
                let key = bucket(index);
                for _ in 0..REVIEW_PER_MINUTE {
                    assert!(windows.allow_key(Scope::ReviewIp, &key, now, 200_000));
                }
            }
        }
        for index in 1..REVIEW_GLOBAL_RPS {
            assert!(limiter.allow(Route::Review, &format!("setup-{index}")));
        }
        for index in 0..COUNT {
            assert!(!limiter.allow(Route::Review, &bucket(index)));
        }
        assert!(limiter.allow(Route::Review, "fresh"));
        assert!(!limiter.allow(Route::Review, "no-slots"));
    }

    #[tokio::test(start_paused = true)]
    async fn full_map_reclaims_the_oldest_expired_slot_on_admission() {
        let limiter = RateLimiter::new(2);
        assert!(limiter.allow(Route::Session, "oldest"));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(allow_session_key(&limiter, "second"));
        tokio::time::advance(KEY_WINDOW).await;

        for _ in 0..STATE_PER_MINUTE {
            assert!(limiter.allow(Route::State, "fresh"));
        }
        assert!(!limiter.allow(Route::State, "fresh"));
        let windows = limiter.windows.lock().unwrap();
        assert_eq!(windows.keyed.len(), 2);
        assert!(!windows.keyed.contains_key(&(Scope::SessionIp, "oldest".into())));
        assert!(windows.keyed.contains_key(&(Scope::CompleteSession, "second".into())));
    }

    #[tokio::test(start_paused = true)]
    async fn completion_lookup_and_session_denial_do_not_charge_ip_or_global() {
        let limiter = RateLimiter::new(100);
        for index in 0..COMPLETE_PER_MINUTE {
            assert!(limiter.allow_completion(&format!("bucket-{index}"), Some("one-session")));
        }
        for _ in 0..(COMPLETE_PER_MINUTE + 1) {
            assert!(limiter.allows_completion_lookup("fresh"));
            assert!(!limiter.allow_completion("fresh", Some("one-session")));
        }
        {
            let windows = limiter.windows.lock().unwrap();
            assert_eq!(
                windows.global[Route::Complete as usize].unwrap().hits,
                COMPLETE_PER_MINUTE
            );
            assert!(!windows.keyed.contains_key(&(Scope::CompleteIp, "fresh".into())));
        }
        for _ in 0..COMPLETE_PER_MINUTE {
            assert!(limiter.allow_completion("fresh", None));
        }
        assert!(!limiter.allows_completion_lookup("fresh"));
        assert!(!limiter.allow_completion("fresh", Some("new-session")));
        let windows = limiter.windows.lock().unwrap();
        assert!(
            !windows
                .keyed
                .contains_key(&(Scope::CompleteSession, "new-session".into()))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn completion_renews_known_expired_keys_without_leaving_stale_index_entries() {
        let limiter = RateLimiter::new(2);
        assert!(allow_session_key(&limiter, "existing-session"));
        assert!(limiter.allow(Route::Complete, "old-ip"));
        for bucket in ["fresh-ip", "other-fresh-ip"] {
            tokio::time::advance(KEY_WINDOW).await;
            assert!(limiter.allow_completion(bucket, Some("existing-session")));
            let windows = limiter.windows.lock().unwrap();
            assert_eq!(windows.keyed.len(), 2);
            assert_eq!(windows.expirations.len(), 2);
            assert!(
                windows
                    .keyed
                    .contains_key(&(Scope::CompleteSession, "existing-session".into()))
            );
            assert!(windows.keyed.contains_key(&(Scope::CompleteIp, bucket.into())));
        }
    }

    #[test]
    fn global_ceilings_are_ten_times_the_previous_values() {
        let limits = [
            Route::Session,
            Route::Complete,
            Route::State,
            Route::Review,
            Route::CapChallenge,
            Route::CapRedeem,
        ]
        .map(Route::global_rps);
        assert_eq!(limits, [1_000, 1_000, 1_500, 250, 3_000, 3_000]);
    }

    #[tokio::test(start_paused = true)]
    async fn sweeper_removes_expired_keys_and_preserves_live_windows() {
        let limiter = Arc::new(RateLimiter::new(2));
        let task = {
            let limiter = Arc::clone(&limiter);
            tokio::spawn(async move { limiter.run_sweeper().await })
        };
        tokio::task::yield_now().await;
        assert!(limiter.allow(Route::Session, "expired"));
        tokio::time::advance(Duration::from_secs(15)).await;
        for _ in 0..COMPLETE_PER_MINUTE {
            assert!(allow_session_key(&limiter, "live"));
        }
        tokio::time::advance(Duration::from_secs(15)).await;
        tokio::task::yield_now().await;
        assert_eq!(limiter.windows.lock().unwrap().keyed.len(), 2);
        tokio::time::advance(SWEEP_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(limiter.windows.lock().unwrap().keyed.len(), 1);
        assert!(!allow_session_key(&limiter, "live"));
        assert!(limiter.allow(Route::State, "new"));
        assert_eq!(limiter.windows.lock().unwrap().keyed.len(), 2);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
}
