//! Process-local observations used to assess whether capd served a whole verification window.

use std::collections::HashSet;

const PROBE_INTERVAL: i64 = 15;

#[derive(Default)]
pub(super) struct CapHealth {
    last_probe_started: Option<i64>,
    healthy_since: Option<i64>,
    last_outage: Option<i64>,
    outage_generation: u64,
    sessions_in_baseline_second: HashSet<String>,
}

impl CapHealth {
    pub(super) fn bootstrapped(&mut self, now: i64) {
        self.last_probe_started = Some(now);
        self.healthy_since.get_or_insert(now);
    }

    pub(super) fn start_probe(&mut self, now: i64) -> Option<u64> {
        if self
            .last_probe_started
            .is_some_and(|started| now.saturating_sub(started) < PROBE_INTERVAL)
        {
            return None;
        }
        self.last_probe_started = Some(now);
        Some(self.outage_generation)
    }

    pub(super) fn finish_probe(&mut self, now: i64, healthy: bool, generation: u64) {
        if !healthy {
            self.outage(now);
        } else if generation == self.outage_generation {
            // A successful probe that started before an observed outage cannot establish recovery.
            self.healthy_since.get_or_insert(now);
        }
    }

    pub(super) fn outage(&mut self, now: i64) {
        self.last_outage = Some(self.last_outage.map_or(now, |previous| previous.max(now)));
        self.healthy_since = None;
        self.outage_generation += 1;
        self.sessions_in_baseline_second.clear();
    }

    pub(super) fn starts_in_baseline_second(&self, at: i64) -> bool {
        self.healthy_since == Some(at) && self.last_outage.is_none_or(|outage| outage < at)
    }

    pub(super) fn remember_start(&mut self, sid: String, at: i64) {
        if self.starts_in_baseline_second(at) {
            self.sessions_in_baseline_second.insert(sid);
        }
    }

    pub(super) fn healthy_whole_window(&self, sid: &str, created_at: i64, now: i64) -> bool {
        // Persisted timestamps only have second precision. An equal timestamp needs
        // an in-process observation that the baseline was already healthy at creation.
        created_at <= now
            && self.last_outage.is_none_or(|outage| outage < created_at)
            && self.healthy_since.is_some_and(|since| {
                since < created_at || since == created_at && self.sessions_in_baseline_second.contains(sid)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_second_as_bootstrap_needs_a_known_start() {
        let mut health = CapHealth::default();
        assert!(!health.healthy_whole_window("old", 100, 100));
        health.bootstrapped(100);
        health.remember_start("new".to_owned(), 100);
        assert!(!health.healthy_whole_window("old", 100, 101));
        assert!(health.healthy_whole_window("new", 100, 101));
        assert!(health.healthy_whole_window("later", 101, 101));
    }

    #[test]
    fn outage_invalidates_prior_windows_and_overlapping_probe() {
        let mut health = CapHealth::default();
        health.bootstrapped(100);
        assert_eq!(health.start_probe(114), None);
        let old_probe = health.start_probe(115).unwrap();
        health.outage(115);
        health.finish_probe(115, true, old_probe);
        assert!(!health.healthy_whole_window("joined", 110, 115));
        assert!(!health.healthy_whole_window("joined", 116, 119));
        let probe = health.start_probe(130).unwrap();
        health.finish_probe(130, true, probe);
        assert!(!health.healthy_whole_window("joined", 115, 130));
        assert!(!health.healthy_whole_window("joined", 122, 130));
        assert!(health.healthy_whole_window("later", 131, 132));
        let probe = health.start_probe(145).unwrap();
        health.finish_probe(145, false, probe);
        assert!(!health.healthy_whole_window("later", 131, 145));
    }
}
