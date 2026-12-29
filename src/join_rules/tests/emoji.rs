use super::*;

const NAME: [u8; 16] = [0xab; 16];

fn emoji_supported(rule: JoinRule, episodes: &[Episode]) -> bool {
    emoji_supported_at(rule, episodes, ControlFloors::default())
}

fn name_rule() -> JoinRule {
    JoinRule::parse(
        &format!("emoji_v1:{CHAT}:name:{}+no_username", hex::encode(NAME)),
        CUTOFF,
    )
    .unwrap()
}

fn status_rule() -> JoinRule {
    JoinRule::parse(&format!("emoji_v1:{CHAT}:status:42+no_username"), CUTOFF).unwrap()
}

fn rows() -> Vec<Episode> {
    let mut rows = seed(|_| Cohort::Positive);
    for row in &mut rows {
        let positive = row.cohort == Cohort::Positive;
        row.traits = derive_traits(
            JoinIdentity {
                username: Some(false),
                ..Default::default()
            },
            None,
            row.user,
            CUTOFF,
        )
        .with_emoji(
            CHAT,
            Some(if positive { NAME } else { [0; 16] }),
            Some(if positive { 42 } else { 0 }),
            positive,
        );
    }
    rows
}

#[test]
fn shadow_requirement_tracks_the_mature_floor_and_keeps_the_pooled_limit() {
    for (mature, expected) in [(8, 3), (9, 3), (10, 4), (15, 5), (27, 9), (28, 10), (30, 10)] {
        let floors = ControlFloors {
            mature,
            ..ControlFloors::default()
        };
        assert_eq!(floors.shadow_accounts(), expected);
    }
    assert_eq!(ControlFloors::default().shadow_accounts(), 10);
}

#[test]
fn scoped_targets_can_start_shadow_without_lowering_pooled_or_enforcement_floors() {
    let small = ControlFloors {
        baseline: 13,
        mature: 9,
    };
    let mut activity = BTreeMap::from([(
        CHAT,
        ChatActivity {
            speakers: 51,
            passers: 51,
            target: small,
            enforced: ControlFloors::default(),
            history_since: None,
            hours: 3,
        },
    )]);
    let mut data = rows();
    data.retain(|row| row.cohort != Cohort::Baseline || row.user < 24);
    let proposals =
        |data: &[Episode], activity: &BTreeMap<i64, ChatActivity>| mine(data, CUTOFF, &HashSet::new(), &[], activity).0;
    assert!(run(&data).0.is_empty());
    assert_eq!(proposals(&data, &activity).len(), 2);
    assert!(!emoji_supported_at(
        name_rule(),
        &data,
        ControlFloors::for_rule(name_rule(), &activity)
    ));
    activity.get_mut(&CHAT).unwrap().enforced = small;
    assert!(emoji_supported_at(
        name_rule(),
        &data,
        ControlFloors::for_rule(name_rule(), &activity)
    ));
    let mut pooled = seed(|_| Cohort::Positive);
    pooled.retain(|row| row.cohort != Cohort::Baseline || row.user < 24);
    assert!(proposals(&pooled, &activity).is_empty());
    assert_eq!(
        ControlFloors::for_rule(JoinRule::parse(PAIR, CUTOFF).unwrap(), &activity),
        ControlFloors::default()
    );
    let other = BTreeMap::from([(OTHER_CHAT, activity[&CHAT])]);
    assert!(proposals(&data, &other).is_empty());
    data.retain(|row| row.user != 23);
    assert!(proposals(&data, &activity).is_empty());
    // A single matching baseline or trusted release must veto even the smallest group.
    for i in [5, 25] {
        let mut counter = rows();
        counter[i].traits = counter[i].traits.with_emoji(CHAT, Some(NAME), Some(42), false);
        assert!(proposals(&counter, &activity).is_empty());
    }
}

#[test]
fn progress_uses_one_local_pattern_and_its_own_days_per_kind() {
    let mut data = rows();
    for (index, row) in data[..5].iter_mut().enumerate() {
        row.at = AT + if index < 3 { 0 } else { DAY };
        row.traits = row.traits.with_emoji(
            CHAT,
            Some(if index < 3 { NAME } else { [2; 16] }),
            Some(if index == 0 { 43 } else { 42 }),
            true,
        );
    }
    let mut duplicate = rows().remove(0);
    duplicate.at = AT + 2 * DAY;
    data.insert(0, duplicate);
    let mut foreign = rows();
    for row in &mut foreign {
        row.chat = OTHER_CHAT;
        row.traits.chat = OTHER_CHAT;
    }
    data.extend(foreign);
    let [Some(name), Some(status)] = emoji_progress(&data, CHAT) else {
        panic!()
    };
    assert_eq!((name.accounts, name.days), (3, 1));
    assert_eq!((status.accounts, status.days), (4, 2));
    assert_eq!((name.baseline, name.trusted, name.mature), (20, 5, 1));
    let other = emoji_progress(&data, OTHER_CHAT)[0].unwrap();
    assert_eq!((other.accounts, other.days), (5, 2));
    assert_eq!(emoji_progress(&data, -100111), [None, None]);
}

#[test]
fn progress_requires_human_evidence_and_known_distinct_controls() {
    let mut data = rows();
    data[0].traits.human = false;
    data[1].cohort = Cohort::RaidJoin { at: AT };
    data[2].traits.name = None;
    data[3].traits.status = Some(0);
    data[4].traits.chat = OTHER_CHAT;
    data[5].traits.name = None;
    data[6].user = data[7].user;
    data[25].traits.status = None;
    data[26].user = data[27].user;
    data[28].traits = data[28].traits.emoji_only();
    data.last_mut().unwrap().veto_only_passer = true;
    let [Some(name), Some(status)] = emoji_progress(&data, CHAT) else {
        panic!()
    };
    assert_eq!(
        (name.accounts, name.days, name.baseline, name.trusted, name.mature),
        (1, 1, 18, 4, 0)
    );
    assert_eq!(
        (
            status.accounts,
            status.days,
            status.baseline,
            status.trusted,
            status.mature
        ),
        (1, 1, 19, 3, 0)
    );
    for row in &mut data {
        row.traits.status = None;
    }
    assert_eq!(emoji_progress(&data, CHAT), [Some(name), None]);
}

#[test]
fn exact_canonical_keys_require_a_distinct_modifier_and_hide_identifiers() {
    let name = name_rule();
    let status = status_rule();
    for rule in [name, status] {
        assert_eq!(JoinRule::parse(&rule.key(), CUTOFF), Some(rule));
        assert!(rule.label().contains("表情符號"));
        assert!(!rule.label().contains(&CHAT.to_string()));
        assert!(!rule.label().contains(&hex::encode(NAME)));
        assert!(!rule.label().contains("42"));
    }
    for anchor in [
        format!("emoji_v1:{CHAT}:name:{}", hex::encode([0; 16])),
        format!("emoji_v1:{CHAT}:name:{}", hex::encode_upper(NAME)),
        format!("emoji_v1:{CHAT}:name:ab"),
        format!("emoji_v1:{CHAT}:name:*"),
        format!("emoji_v1:{CHAT}:status:0"),
        format!("emoji_v1:{CHAT}:status:042"),
        format!("emoji_v1:{CHAT}:status:-42"),
        format!("emoji_v1:{CHAT}:status:*"),
        format!("emoji_v2:{CHAT}:status:42"),
        "emoji_v1:0:status:42".to_owned(),
        "emoji_v1:42:status:42".to_owned(),
    ] {
        assert!(
            JoinRule::parse(&format!("{anchor}+no_username"), CUTOFF).is_none(),
            "{anchor}"
        );
    }
    for (rule, invalid) in [
        (name, "promo_name"),
        (name, "styled_name"),
        (status, "premium"),
        (status, "no_username+no_username"),
        (status, "no_username+new_account"),
        (status, "bio_ad+has_bio"),
        (status, "new_account+no_avatar+no_username"),
    ] {
        let key = rule.key();
        let (anchor, _) = key.split_once('+').unwrap();
        assert!(JoinRule::parse(anchor, CUTOFF).is_none());
        assert!(JoinRule::parse(&format!("{anchor}+{invalid}"), CUTOFF).is_none());
    }
    assert!(!name.overlaps(status));
    let extended = JoinRule::parse(&format!("{}+promo_name", name.key()), CUTOFF).unwrap();
    assert!(name.overlaps(extended));
    assert!(!extended.overlaps(JoinRule::parse("no_username+promo_name", CUTOFF).unwrap()));
    assert!(
        !name.overlaps(
            JoinRule::parse(&name.key().replace(&CHAT.to_string(), &OTHER_CHAT.to_string()), CUTOFF).unwrap()
        )
    );
    assert!(!status.overlaps(JoinRule::parse(&status.key().replace(":42+", ":43+"), CUTOFF).unwrap()));
}

#[test]
fn identity_prefilter_defers_status_but_final_match_requires_exact_known_values() {
    let traits = rows()[0].traits;
    let name = name_rule();
    let status = status_rule();
    assert!(!name.needs_profile());
    assert!(status.needs_profile());
    let with_profile = JoinRule::parse(&name.key().replace("no_username", "has_bio"), CUTOFF).unwrap();
    assert!(with_profile.needs_profile());
    assert_eq!(with_profile.matches(&traits), None);
    let unknown = traits.with_emoji(CHAT, None, None, false);
    assert!(status.identity_matches(&unknown));
    assert!(!name.identity_matches(&unknown));
    let foreign = traits.with_emoji(OTHER_CHAT, Some(NAME), Some(42), true);
    for rule in [name, status] {
        assert!(rule.identity_matches(&traits));
        assert!(!rule.identity_matches(&foreign));
        assert_eq!(rule.matches(&foreign), None);
        assert_eq!(rule.matches(&unknown), None);
        assert_eq!(
            rule.matches(&traits.with_emoji(CHAT, Some([0; 16]), Some(0), false)),
            Some(false)
        );
        assert_eq!(
            rule.matches(&traits.with_emoji(CHAT, Some([2; 16]), Some(43), false)),
            Some(false)
        );
        assert_eq!(
            rule.matches(&traits.with_emoji(CHAT, Some(NAME), Some(42), false)),
            Some(true)
        );
    }
}

#[test]
fn human_removals_without_links_support_both_keys_and_require_local_controls() {
    let mut data = rows();
    let (created, _) = run(&data);
    assert_eq!(created.len(), 2);
    for rule in [name_rule(), status_rule()] {
        let proposal = created.iter().find(|p| p.rule == rule).unwrap();
        assert_eq!(proposal.group, EvidenceGroup::Moderator);
        assert_eq!((proposal.counts.accounts, proposal.counts.days), (5, 2));
        assert_eq!(activation_support(rule, &data), (5, 1, 0));
        assert!(emoji_supported(rule, &data));
        assert!(!emoji_supported(rule, &data[1..]));
    }
    data[5].traits = data[5].traits.with_emoji(CHAT, None, Some(0), false);
    assert!(!emoji_supported(name_rule(), &data));
    assert!(emoji_supported(status_rule(), &data));
    data[5].traits = data[5].traits.with_emoji(CHAT, Some([0; 16]), Some(0), false);
    data[25].chat = OTHER_CHAT;
    assert!(run(&data).0.is_empty());
    data[25].chat = CHAT;
    data[25].traits = data[25].traits.with_emoji(CHAT, Some(NAME), Some(43), false);
    assert!(!emoji_supported(name_rule(), &data));
    assert!(emoji_supported(status_rule(), &data));
    let passer = data.last_mut().unwrap();
    passer.veto_only_passer = true;
    passer.traits = passer.traits.with_emoji(CHAT, Some([0; 16]), Some(42), false);
    assert_eq!(activation_support(status_rule(), &data), (5, 0, 1));
    assert!(run(&data).0.is_empty());
}

#[test]
fn a_single_baseline_match_cannot_be_diluted_by_more_clean_accounts() {
    let mut data = rows();
    let rule = status_rule();
    // More than 50 known accounts would put one hit below the ordinary 2% cap.
    for user in 100..200 {
        data.push(Episode {
            user,
            at: AT,
            chat: CHAT,
            cohort: Cohort::Baseline,
            veto_only_passer: false,
            traits: data[5].traits.emoji_only(),
        });
    }
    assert!(emoji_supported(rule, &data));
    let current = data[5].traits;
    data[5].traits = current.with_emoji(CHAT, Some([0; 16]), Some(42), false);
    let old_user = data[5].user;
    for cohort in [Cohort::Baseline, Cohort::Trusted] {
        data.push(Episode {
            user: old_user,
            at: AT + DAY,
            chat: CHAT,
            cohort,
            veto_only_passer: false,
            traits: current.emoji_only(),
        });
    }
    let observed = measure(rule, &data);
    assert_eq!((observed.baseline_hits, observed.baseline_known), (1, 120));
    assert_eq!(activation_support(rule, &data), (5, 1, 1));
    assert!(!emoji_supported(rule, &data));
    assert!(run(&data).0.iter().all(|p| p.rule != rule));
    assert!(emoji_supported(name_rule(), &data));
}

#[test]
fn only_the_whole_known_combination_in_this_group_counts_as_a_control() {
    let mut data = rows();
    let mut extra = rows().remove(0);
    extra.user = 51;
    extra.cohort = Cohort::Trusted;
    extra.chat = OTHER_CHAT;
    extra.traits = extra.traits.with_emoji(OTHER_CHAT, Some(NAME), Some(42), false);
    data.push(extra);
    let rule = name_rule();
    assert!(emoji_supported(rule, &data));
    let trusted = &mut data[25];
    trusted.traits = derive_traits(
        JoinIdentity {
            username: Some(true),
            ..Default::default()
        },
        None,
        trusted.user,
        CUTOFF,
    )
    .with_emoji(CHAT, Some(NAME), None, false);
    assert!(emoji_supported(rule, &data));
    data[25].traits =
        derive_traits(JoinIdentity::default(), None, 31, CUTOFF).with_emoji(CHAT, Some(NAME), None, false);
    assert!(!emoji_supported(rule, &data));
    assert_eq!(activation_support(rule, &data), (5, 1, 0));
}

#[test]
fn no_pooling_of_chats_keys_bots_gate_or_raid_events_and_rejoins() {
    for cohort in [
        Cohort::VerificationRejected { at: AT },
        Cohort::UnstartedTimeout { at: AT },
        Cohort::RaidJoin { at: AT },
    ] {
        let mut data = rows();
        for row in &mut data[..5] {
            row.cohort = cohort;
        }
        assert!(emoji_candidates(&data, CUTOFF).is_empty());
        assert!(!emoji_supported(name_rule(), &data));
    }
    let mut data = rows();
    data[0].traits = data[0].traits.with_emoji(CHAT, Some(NAME), Some(42), false);
    assert!(run(&data).0.is_empty());
    data[0].chat = OTHER_CHAT;
    data[0].traits = data[0].traits.with_emoji(OTHER_CHAT, Some(NAME), Some(42), true);
    assert!(run(&data).0.is_empty());
    data[0].chat = CHAT;
    data[0].traits = data[0].traits.with_emoji(CHAT, Some([2; 16]), Some(43), true);
    assert!(run(&data).0.is_empty());
    data[0].traits = data[1].traits;
    for row in &mut data[..5] {
        row.at = AT;
    }
    let mut repeat = rows().remove(0);
    repeat.at = AT + DAY;
    data.insert(0, repeat);
    assert!(run(&data).0.is_empty());
    assert_eq!(activation_support(name_rule(), &data), (5, 1, 0));
    data.remove(2);
    assert!(emoji_candidates(&data, CUTOFF).is_empty());
}

#[test]
fn emoji_only_observations_cannot_replace_an_ordinary_gate_episode() {
    let mut data = rows();
    for row in &mut data {
        row.traits = row.traits.emoji_only();
    }
    assert!(emoji_supported(name_rule(), &data));
    let mut ordinary = seed(|at| Cohort::VerificationRejected { at });
    let mut foreign = anchor_row(
        1,
        AT + 2 * DAY,
        Cohort::VerificationRejected { at: AT + 2 * DAY },
        Some(false),
    );
    foreign.chat = OTHER_CHAT;
    foreign.traits = foreign.traits.emoji_only();
    let pair = JoinRule::parse(PAIR, CUTOFF).unwrap();
    assert_eq!(pair.matches(&foreign.traits), None);
    ordinary.push(foreign);
    assert_eq!(run(&ordinary).0[0].rule, pair);
}
