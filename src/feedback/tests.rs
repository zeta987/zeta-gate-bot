use super::*;
use Label::{Regular, Released, Removed};
use Signal::*;

fn signals(first: Signal, second: Signal, present: bool) -> Signals {
    let mut values = Signals::default();
    values.set(first, Some(present));
    values.set(second, Some(present));
    values
}

fn sample(user: i64, label: Label, signals: Signals) -> Sample {
    Sample {
        user,
        at: DAY * (10 + user % 2),
        label,
        signals,
    }
}

fn training(first: Signal, second: Signal) -> Vec<Sample> {
    (1..=5)
        .map(|id| sample(id, Removed, signals(first, second, true)))
        .chain((11..=15).map(|id| sample(id, Regular, signals(first, second, false))))
        .collect()
}

#[test]
fn a_known_pair_can_prompt_review_without_bio_or_other_profile_information() {
    let data = training(PromoName, NoUsername);
    let model = Model::learn(&data);
    let mut target = signals(PromoName, NoUsername, true);
    let result = model.assess(90, target);
    let rule = result.rule.unwrap();
    assert_eq!(rule.pair, [PromoName, NoUsername]);
    assert_eq!((rule.removed, rule.controls), (5, 5));
    assert_eq!(result.points, 100);
    assert_eq!(model.summary().rules, [rule]);
    target.set(PromoName, None);
    assert!(model.assess(90, target).rule.is_none());
    target.set(PromoName, Some(false));
    assert!(model.assess(90, target).rule.is_none());
    target.set(NoUsername, None);
    assert_eq!(model.assess(90, target), Assessment::default());
    assert_eq!(Model::learn(&[]).summary(), Summary::default());
}

#[test]
fn common_descriptors_and_single_source_pairs_cannot_trigger_review() {
    for (first, second) in [
        (Premium, Latin),
        (NoUsername, NoAvatar),
        (HasBio, HasChannel),
        (NameEmoji, Styled),
        (NameEmoji, PromoName),
        (PromoName, Styled),
        (Status, Premium),
        (HasBio, BioDestination),
        (BioDestination, BioAd),
        (HasChannel, ChannelDestination),
        (SharedAvatar, NoAvatar),
        (BioAd, BioAd),
    ] {
        let model = Model::learn(&training(first, second));
        assert!(model.summary().rules.is_empty(), "{first:?} {second:?}");
        assert!(model.assess(80, signals(first, second, true)).rule.is_none());
    }
}

#[test]
fn unknown_or_separate_observations_do_not_create_a_pair_or_a_negative() {
    let target = signals(PromoName, NoUsername, true);
    let mut data = training(PromoName, NoUsername);
    let mut first = target;
    first.set(NoUsername, None);
    let mut second = target;
    second.set(PromoName, None);
    for missing in [0, 9] {
        let mut sparse = data.clone();
        let mut other = sparse[missing];
        sparse[missing].signals = first;
        other.signals = second;
        sparse.push(other);
        assert!(Model::learn(&sparse).assess(90, target).rule.is_none());
    }
    // A control's independent partial snapshots cannot be combined into a veto.
    data.push(sample(80, Regular, first));
    data.push(sample(80, Released, second));
    let rule = Model::learn(&data).assess(90, target).rule.unwrap();
    assert_eq!(rule.controls, 5);
    data.push(sample(80, Released, target));
    assert!(Model::learn(&data).assess(90, target).rule.is_none());
}

#[test]
fn control_matches_and_reversals_take_effect_on_the_next_snapshot() {
    let mut data = training(BioAd, NoUsername);
    let target = signals(BioAd, NoUsername, true);
    let initial = Model::learn(&data).summary();
    for label in [Released, Regular] {
        data.push(sample(20, label, target));
        data.push(sample(20, Regular, Signals::default()));
        let model = Model::learn(&data);
        assert!(model.summary().rules.is_empty());
        assert!(model.assess(99, target).rule.is_none());
        assert!(model.assess(20, target).rule.is_none());
        data.truncate(10);
        assert_eq!(Model::learn(&data).summary(), initial);
    }
    data.push(sample(5, Released, target));
    let summary = Model::learn(&data).summary();
    assert_eq!((summary.removed, summary.released, summary.regular), (4, 1, 5));
    assert!(summary.rules.is_empty());
    data.reverse();
    assert_eq!(Model::learn(&data).summary(), summary);
}

#[test]
fn repeated_accounts_and_rejoins_do_not_create_support_or_an_extra_day() {
    let target = signals(SharedAvatar, NoUsername, true);
    let mut data = training(SharedAvatar, NoUsername);
    let original = Model::learn(&data).summary();
    data.extend_from_within(..);
    data.push(sample(0, Released, target));
    data.push(sample(-1, Regular, target));
    assert_eq!(Model::learn(&data).summary(), original);
    data.retain(|s| s.user != 5);
    assert!(Model::learn(&data).assess(99, target).rule.is_none());
    let mut one_day = training(SharedAvatar, NoUsername);
    for row in &mut one_day {
        row.at = DAY - 1;
    }
    one_day.push(Sample { at: DAY, ..one_day[0] });
    one_day.reverse();
    assert!(Model::learn(&one_day).summary().rules.is_empty());
    one_day.push(Sample {
        user: 6,
        at: DAY,
        ..one_day[0]
    });
    let model = Model::learn(&one_day);
    assert_eq!(model.assess(99, target).rule.unwrap().removed, 6);
    assert!(model.assess(6, target).rule.is_none());
    assert_eq!(model.assess(1, target).rule.unwrap().removed, 5);
}

#[test]
fn target_subtraction_matches_rebuilding_without_the_target() {
    let mut data = training(PromoName, NoUsername);
    data.push(sample(6, Removed, signals(PromoName, NoUsername, true)));
    data.push(sample(16, Released, signals(PromoName, NoUsername, false)));
    data.extend_from_within(..);
    let model = Model::learn(&data);
    for id in 1..=17 {
        let rest: Vec<_> = data.iter().copied().filter(|s| s.user != id).collect();
        let subject = signals(PromoName, NoUsername, true);
        assert_eq!(model.assess(id, subject), Model::learn(&rest).assess(id, subject));
    }
    assert!(
        Model::learn(&data[..10])
            .assess(11, signals(PromoName, NoUsername, true))
            .rule
            .is_none()
    );
}

#[test]
fn ranking_is_signed_bounded_and_does_not_stack_correlated_signals() {
    let mut data = Vec::new();
    for (label, base, count) in [(Removed, 0, 7), (Regular, 10, 3)] {
        for i in 1..=10 {
            let mut values = signals(Latin, Styled, i <= count);
            values.set(Premium, Some(i > count));
            data.push(sample(base + i, label, values));
        }
    }
    let model = Model::learn(&data);
    let mut target = signals(Latin, Styled, true);
    assert_eq!(model.assess(70, target).points, 33);
    target.set(Styled, None);
    assert_eq!(model.assess(70, target).points, 33);
    target.set(Premium, Some(true));
    assert_eq!(model.assess(70, target).points, 0);
    target.set(Latin, None);
    assert_eq!(model.assess(70, target).points, -33);
    assert!(model.summary().weights.contains(&(Premium, -33)));
    for row in &mut data {
        row.signals.set(Premium, Some(row.label == Regular));
    }
    assert_eq!(Model::learn(&data).assess(70, target).points, -100);
    assert_eq!(Model::learn(&data[..14]).assess(70, target).points, 0);
}

#[test]
fn weak_or_rare_enrichment_does_not_produce_an_automatic_rule() {
    let mut data = training(ChannelDestination, NoUsername);
    data.extend((20..=80).map(|u| sample(u, Removed, signals(ChannelDestination, NoUsername, false))));
    assert!(Model::learn(&data).summary().rules.is_empty());
    let mut close = training(Premium, NoAvatar);
    for s in &mut close {
        s.signals.set(Premium, Some(s.user == 1));
    }
    assert!(
        !Model::learn(&close)
            .summary()
            .weights
            .iter()
            .any(|(k, _)| *k == Premium)
    );
}

#[test]
fn overlapping_rules_have_a_deterministic_winner_and_one_bounded_score() {
    let mut data = training(PromoName, NoUsername);
    for row in &mut data {
        row.signals.set(BioAd, Some(row.label == Removed));
    }
    let target = data[0].signals;
    let model = Model::learn(&data);
    let report = model.summary();
    assert_eq!(report.rules.len(), 3);
    let assessment = model.assess(100, target);
    assert_eq!(assessment.rule, Some(report.rules[0]));
    assert_eq!(assessment.points, 100);
    data.reverse();
    let reordered = Model::learn(&data);
    assert_eq!(reordered.summary(), report);
    assert_eq!(reordered.assess(100, target), assessment);
}

#[test]
fn broad_emoji_presence_never_generates_a_review_pair_even_with_an_anchor() {
    for broad in [NameEmoji, Status] {
        for other in Signal::ALL {
            let model = Model::learn(&training(broad, other));
            assert!(
                model
                    .patterns
                    .iter()
                    .all(|p| p.pair.is_none_or(|pair| !pair.contains(&broad)))
            );
            assert!(model.summary().rules.is_empty(), "{broad:?} {other:?}");
            assert!(model.assess(90, signals(broad, other, true)).rule.is_none());
        }
        let mut data = training(broad, broad);
        for (group, points) in [(Removed, 100), (Regular, -100)] {
            for row in &mut data {
                row.signals.set(broad, Some(row.label == group));
            }
            let model = Model::learn(&data);
            assert_eq!(model.summary().weights, [(broad, points)]);
            let result = model.assess(90, signals(broad, broad, true));
            assert_eq!(result.points, points);
            assert!(result.rule.is_none());
        }
    }
}

#[test]
fn emoji_do_not_suppress_an_independent_non_emoji_review() {
    let mut data = training(PromoName, NoUsername);
    let expected = Model::learn(&data).summary().rules;
    for row in &mut data {
        row.signals.set(NameEmoji, Some(row.label == Removed));
        row.signals.set(Status, Some(row.label == Removed));
    }
    let model = Model::learn(&data);
    assert_eq!(model.summary().rules, expected);
    assert_eq!(model.assess(90, data[0].signals).rule, Some(expected[0]));
    let mut target = data[0].signals;
    target.set(NoUsername, None);
    assert!(model.assess(90, target).rule.is_none());
}
