use serde_json::{Value, json};
use zeta_gate::gate::policy::{
    CapDecision, CapPolicy, DAY, Outcome, TargetVerdict, check_initiator, check_target, decide, fail_ban_seconds,
    kick_cooldown_seconds, tenure_days,
};

fn assess(result: Value, attempts: i64, ip_users: i64) -> CapDecision {
    decide(
        &result,
        CapPolicy {
            fail_prefixes: &[
                "cdp_".into(),
                "agent:".into(),
                "behavior:".into(),
                "bh_".into(),
                "injected_globals".into(),
            ],
            review_prefixes: &["ua_hints".into()],
            attempts,
            max_attempts: 3,
            ip_users,
            ip_max_users: 4,
        },
    )
}

#[test]
fn failed_verification_retries_until_budget_is_spent() {
    let retry = assess(json!({"success":false,"error":"Token expired"}), 1, 5);
    assert_eq!(retry.outcome, Outcome::Retry);
    assert_eq!(retry.reason, "cap_failed:Token expired");
    let fail = assess(json!({"success":false}), 3, 0);
    assert_eq!(fail.outcome, Outcome::Fail);
    assert_eq!(fail.reason, "cap_failed:siteverify_failed");
}

#[test]
fn risk_markers_use_ordered_deduplication_and_fail_before_review() {
    let report = json!({
        "success": true,
        "riskFlags": ["ua_hints_blank", "cdp_console_trap", 8, "agent:scanner"],
        "behavior": {"verdict": "automated", "agent": {"name": "scanner"}},
        "agent": {"name": "scanner"},
        "rules": ["a", "b", "a"]
    });
    let decision = assess(report, 1, 99);
    assert_eq!(decision.outcome, Outcome::Fail);
    assert_eq!(
        decision.reason,
        "risk:cdp_console_trap,agent:scanner,behavior:automated"
    );
    assert_eq!(
        decision.flags,
        [
            "ua_hints_blank",
            "cdp_console_trap",
            "agent:scanner",
            "behavior:automated",
            "rule:a",
            "rule:b"
        ]
    );
    let report = json!({"success":true,"behavior":{"verdict":"ok","agent":{"name":"scanner"}}});
    assert_eq!(assess(report, 1, 1).outcome, Outcome::Fail);
}

#[test]
fn baseline_signals_are_reported_without_affecting_the_verdict() {
    let result = assess(
        json!({
            "success":true,
            "riskFlags":["injected_globals", "bh_touch_geometry"],
            "behavior":{"verdict":"suspicious"}
        }),
        1,
        1,
    );
    assert_eq!(result.outcome, Outcome::Pass);
    assert_eq!(
        result.flags,
        ["injected_globals", "bh_touch_geometry", "behavior:suspicious"]
    );
}

#[test]
fn review_markers_and_ip_threshold_apply_to_successes() {
    let marker_review = assess(json!({"success":true,"riskFlags":["ua_hints_blank"]}), 1, 1);
    assert_eq!(marker_review.outcome, Outcome::Review);
    assert_eq!(marker_review.reason, "risk:ua_hints_blank");
    let ip_review = assess(json!({"success":true}), 1, 5);
    assert_eq!(ip_review.outcome, Outcome::Review);
    assert_eq!(ip_review.reason, "ip_users:5");
    assert_eq!(assess(json!({"success":true}), 1, 4).outcome, Outcome::Pass);
}

#[test]
fn verification_ban_steps_escalate_and_cap() {
    assert_eq!(
        (-1..6).map(fail_ban_seconds).collect::<Vec<_>>(),
        [60, 60, 600, 3600, DAY, DAY, DAY]
    );
}

#[test]
fn applies_kick_tenure_cooldown_and_strict_target_boundary() {
    let now = 1000 * DAY;
    for (days, seconds) in [
        (None, 3600),
        (Some(30), 3600),
        (Some(60), 1800),
        (Some(90), 60),
        (Some(120), 60),
    ] {
        assert_eq!(kick_cooldown_seconds(days), seconds);
    }
    assert_eq!(tenure_days(Some(now + 1), now), Some(0));
    assert!(!check_initiator(Some(now - 10 * DAY), now, 30, true).allowed);
    assert!(check_initiator(Some(now - 45 * DAY), now, 30, true).allowed);
    assert_eq!(check_initiator(Some(now - 100 * DAY), now, 30, true).cooldown, 60);
    assert!(check_initiator(None, now, 30, true).allowed);
    assert!(!check_initiator(None, now, 30, false).allowed);
    assert_eq!(check_target(None, now, 30).verdict, TargetVerdict::Unknown);
    assert_eq!(
        check_target(Some(now - 30 * DAY + 1), now, 30).verdict,
        TargetVerdict::Ok
    );
    assert_eq!(
        check_target(Some(now - 30 * DAY), now, 30).verdict,
        TargetVerdict::TooOld
    );
}
