//! Pure decision rules for Cap verdicts, verification bans, and community kicks.

use std::collections::HashSet;

use serde_json::Value;

pub const DAY: i64 = 86_400;
const KICK_COOLDOWN_TIERS: [(i64, i64); 3] = [(90, 60), (60, 30 * 60), (30, 60 * 60)];
const LEGACY_COOLDOWN_SECONDS: i64 = 60 * 60;
const FAIL_BAN_STEPS: [i64; 4] = [60, 10 * 60, 60 * 60, DAY];

pub fn fail_ban_seconds(previous_failures: i64) -> i64 {
    FAIL_BAN_STEPS[previous_failures.clamp(0, FAIL_BAN_STEPS.len() as i64 - 1) as usize]
}

pub fn unstarted_strike(delivered: bool, started: bool, healthy_whole_window: bool, raid_active: bool) -> bool {
    delivered && !started && healthy_whole_window && !raid_active
}

pub fn tenure_days(joined_at: Option<i64>, now: i64) -> Option<i64> {
    joined_at.map(|joined_at| (now.saturating_sub(joined_at) / DAY).max(0))
}

pub fn kick_cooldown_seconds(days: Option<i64>) -> i64 {
    days.and_then(|days| KICK_COOLDOWN_TIERS.iter().find(|(minimum, _)| days >= *minimum))
        .map_or(LEGACY_COOLDOWN_SECONDS, |&(_, seconds)| seconds)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitiatorCheck {
    pub allowed: bool,
    pub days: Option<i64>,
    pub cooldown: i64,
}

pub fn check_initiator(joined_at: Option<i64>, now: i64, min_days: i64, legacy_allowed: bool) -> InitiatorCheck {
    let days = tenure_days(joined_at, now);
    InitiatorCheck {
        allowed: days.map_or(legacy_allowed, |days| days >= min_days),
        days,
        cooldown: kick_cooldown_seconds(days),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetVerdict {
    Ok,
    Unknown,
    TooOld,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetCheck {
    pub verdict: TargetVerdict,
    pub days: Option<i64>,
}

pub fn check_target(joined_at: Option<i64>, now: i64, max_days: i64) -> TargetCheck {
    let verdict = match joined_at {
        None => TargetVerdict::Unknown,
        Some(joined_at) if i128::from(now) - i128::from(joined_at) < i128::from(max_days) * i128::from(DAY) => {
            TargetVerdict::Ok
        }
        Some(_) => TargetVerdict::TooOld,
    };
    TargetCheck {
        verdict,
        days: tenure_days(joined_at, now),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    Review,
    Retry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapDecision {
    pub outcome: Outcome,
    pub reason: String,
    pub flags: Vec<String>,
}

/// Thresholds and effective prefix lists for one siteverify decision.
#[derive(Debug, Clone, Copy)]
pub struct CapPolicy<'a> {
    pub fail_prefixes: &'a [String],
    pub review_prefixes: &'a [String],
    pub attempts: i64,
    pub max_attempts: i64,
    pub ip_users: i64,
    pub ip_max_users: i64,
}

pub fn collect_markers(result: &Value) -> Vec<String> {
    let mut markers: Vec<_> = list_strings(&result["riskFlags"]).map(str::to_owned).collect();
    if let Some(verdict) = result["behavior"]["verdict"]
        .as_str()
        .filter(|value| !value.is_empty() && *value != "ok")
    {
        markers.push(format!("behavior:{verdict}"));
    }
    for agent in [&result["behavior"]["agent"], &result["agent"]] {
        if let Some(name) = agent["name"].as_str().filter(|value| !value.is_empty()) {
            markers.push(format!("agent:{name}"));
        }
    }
    markers.extend(list_strings(&result["rules"]).map(|rule| format!("rule:{rule}")));
    let mut seen = HashSet::new();
    markers.retain(|marker| seen.insert(marker.clone()));
    markers
}

fn list_strings(value: &Value) -> impl Iterator<Item = &str> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str)
}

pub fn decide(result: &Value, policy: CapPolicy<'_>) -> CapDecision {
    if !truthy(&result["success"]) {
        let error = &result["error"];
        let error = match error {
            _ if !truthy(error) => "siteverify_failed".to_owned(),
            Value::String(error) => error.clone(),
            _ => error.to_string(),
        };
        let outcome = if policy.attempts >= policy.max_attempts {
            Outcome::Fail
        } else {
            Outcome::Retry
        };
        return CapDecision {
            outcome,
            reason: format!("cap_failed:{error}"),
            flags: Vec::new(),
        };
    }

    let flags = collect_markers(result);
    for (outcome, prefixes) in [
        (Outcome::Fail, policy.fail_prefixes),
        (Outcome::Review, policy.review_prefixes),
    ] {
        let matching: Vec<_> = flags
            .iter()
            .map(String::as_str)
            .filter(|&marker| {
                !matches!(marker, "injected_globals" | "bh_touch_geometry" | "behavior:suspicious")
                    && prefixes.iter().any(|prefix| marker.starts_with(prefix))
            })
            .collect();
        if !matching.is_empty() {
            return CapDecision {
                outcome,
                reason: format!("risk:{}", matching.join(",")),
                flags,
            };
        }
    }
    if policy.ip_max_users > 0 && policy.ip_users > policy.ip_max_users {
        return CapDecision {
            outcome: Outcome::Review,
            reason: format!("ip_users:{}", policy.ip_users),
            flags,
        };
    }
    CapDecision {
        outcome: Outcome::Pass,
        reason: "ok".to_owned(),
        flags,
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::unstarted_strike;

    #[test]
    fn unstarted_strike_truth_table() {
        for inputs in 0..16 {
            let delivered = inputs & 1 != 0;
            let started = inputs & 2 != 0;
            let healthy = inputs & 4 != 0;
            let raid_active = inputs & 8 != 0;
            assert_eq!(
                unstarted_strike(delivered, started, healthy, raid_active),
                inputs == 0b0101
            );
        }
    }
}
