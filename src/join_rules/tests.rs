use super::*;

mod emoji;

#[test]
fn holdout_assignment_depends_on_group_and_account() {
    let key = [0x42; 32];
    let user = 8_000_000_037;
    assert!(
        is_holdout(&key, CHAT, user),
        "the v2 group/account fixture must be held out"
    );
    assert!(
        !is_holdout(&key, OTHER_CHAT, user),
        "the same account can be enforced in another group"
    );
    assert!(
        !is_holdout(&key, CHAT, user - 1),
        "another account can be enforced in the same group"
    );
}

#[test]
fn holdout_rate_stays_close_to_ten_percent_per_group() {
    for chat in [CHAT, OTHER_CHAT] {
        let count = (1..=10_000).filter(|&user| is_holdout(&[0x42; 32], chat, user)).count();
        assert!((900..=1_100).contains(&count), "group sampled {count} accounts");
    }
}

const CUTOFF: i64 = 8_000_000_000;
const CHAT: i64 = -1001234567890;
const OTHER_CHAT: i64 = -1001234567891;
const AT: i64 = DAY * 20;
const PAIR: &str = "premium+shared_avatar";
const MODIFIERS: &str = "no_username+premium+styled_name";

fn anchor_row(user: i64, at: i64, cohort: Cohort, shared_avatar: Option<bool>) -> Episode {
    Episode {
        chat: CHAT,
        user,
        at,
        cohort,
        veto_only_passer: false,
        traits: derive_traits(
            JoinIdentity {
                premium: Some(true),
                ..Default::default()
            },
            shared_avatar.map(|value| JoinProfile {
                photo_bucket: Some("1"),
                shared_avatar: Some(value),
                ..Default::default()
            }),
            user,
            CUTOFF,
        ),
    }
}

fn seed(group: impl Fn(i64) -> Cohort) -> Vec<Episode> {
    (1..=5)
        .map(|id| {
            let at = AT + (id % 2) * DAY;
            anchor_row(id, at, group(at), Some(true))
        })
        .chain((11..=30).map(|id| anchor_row(id, AT, Cohort::Baseline, Some(false))))
        .chain((31..=35).map(|id| anchor_row(id, AT, Cohort::Trusted, Some(false))))
        .chain([anchor_row(41, AT, Cohort::Passer, Some(false))])
        .collect()
}

fn run(rows: &[Episode]) -> (Vec<Proposal>, Diagnostics) {
    mine(rows, CUTOFF, &HashSet::new(), &[], &BTreeMap::new())
}

fn inspect(rows: &[Episode], key: &str) -> (Option<Proposal>, Diagnostics) {
    let mut diagnostics = Diagnostics::default();
    let rule = JoinRule::parse(key, CUTOFF).unwrap();
    let proposal =
        measure(rule, distinct_gate_episodes(rows)).qualify(rule, ControlFloors::default(), &mut diagnostics);
    (proposal, diagnostics)
}

#[test]
fn canonical_join_keys_and_labels_use_only_join_traits() {
    let rule = JoinRule::parse("shared_avatar+premium", CUTOFF).unwrap();
    assert_eq!(rule.key(), PAIR);
    assert_eq!(rule.label(), "Premium＋大頭貼與至少兩筆被踢紀錄相同");
    assert!(rule.needs_profile());
    assert!(!JoinRule::parse(MODIFIERS, CUTOFF).unwrap().needs_profile());
    for key in [
        "premium+premium",
        "premium+latin_name",
        "premium+shared_avatar+styled_name+new_account",
        "bio_changed",
        "quick_edit",
        "quick_leave",
        "quick_first_post",
        "profile_pointer",
        "emoji_tail",
        "carrier",
    ] {
        assert!(JoinRule::parse(key, CUTOFF).is_none());
        assert!(JoinRule::parse(&format!("premium+shared_avatar+{key}"), CUTOFF).is_none());
    }
}

#[test]
fn rule_traits_must_be_compatible_and_independent() {
    for key in [
        "bio_ad+has_bio",
        "bio_confirmed+has_bio",
        "bio_destination+has_bio",
        "channel_destination+has_channel",
        "bio_confirmed+bio_destination",
        "bio_confirmed+bio_destination+has_bio",
        "no_avatar+shared_avatar",
        "no_avatar+premium+shared_avatar",
        "bio_ad+latin_name+styled_name",
        "latin_name+premium+styled_name",
        "promo_name",
        "promo_name+latin_name",
        "promo_name+shared_avatar+styled_name",
        "promo_name+latin_words+bio_ad",
        "latin_words+latin_caps+shared_avatar",
        "latin_caps+latin_name+bio_confirmed",
        "latin_words+styled_name+shared_avatar",
        "latin_words+new_account+no_username",
        "latin_caps+premium+no_avatar",
        "bio_destination+latin_words",
        "channel_destination+latin_caps+premium",
    ] {
        assert!(JoinRule::parse(key, CUTOFF).is_none(), "{key}");
    }
    for key in [
        "bio_ad+bio_destination",
        "bio_ad+has_bio+premium",
        "bio_confirmed+bio_destination+premium",
        "bio_confirmed+has_bio+has_channel",
        "channel_destination+has_channel+no_username",
        "latin_name+no_avatar+premium",
        "bio_ad+latin_caps",
        "bio_confirmed+latin_words+new_account",
        "latin_caps+shared_avatar",
        "latin_words+shared_avatar",
        "no_username+promo_name",
    ] {
        let rule = JoinRule::parse(key, CUTOFF).unwrap_or_else(|| panic!("{key}"));
        assert_eq!(rule.key(), key);
    }
}

#[test]
fn name_rules_distinguish_missing_categories_from_known_misses() {
    for (kind, key, label) in [
        ("promo", "promo_name", "姓名含高風險廣告詞組"),
        ("words", "latin_words", "姓名由多個英文單字組成"),
        ("caps", "latin_caps", "姓名為全大寫英文長單字"),
    ] {
        let rule = JoinRule::parse(&format!("shared_avatar+{key}"), CUTOFF).unwrap();
        assert_eq!(rule.key(), format!("{key}+shared_avatar"));
        assert_eq!(rule.label(), format!("{label}＋大頭貼與至少兩筆被踢紀錄相同"));
        assert!(rule.needs_profile());
        for name_kind in [
            None,
            Some("unknown"),
            Some("other"),
            Some("words"),
            Some("caps"),
            Some("promo"),
        ] {
            let identity = JoinIdentity {
                name_kind,
                ..Default::default()
            };
            let expected = name_kind.filter(|&s| s != "unknown").map(|s| s == kind);
            let partial = derive_traits(identity, None, 42, CUTOFF);
            assert_eq!(rule.identity_matches(&partial), expected == Some(true));
            assert_eq!(rule.matches(&partial), None);
            let profile = JoinProfile {
                shared_avatar: Some(true),
                ..Default::default()
            };
            assert_eq!(
                rule.matches(&derive_traits(identity, Some(profile), 42, CUTOFF)),
                expected
            );
        }
    }
}

#[test]
fn promo_name_and_a_non_name_modifier_can_be_mined_without_a_profile() {
    let mut rows = seed(|_| Cohort::Positive);
    for row in &mut rows {
        let identity = JoinIdentity {
            name_kind: Some(if row.cohort == Cohort::Positive {
                "promo"
            } else {
                "other"
            }),
            username: Some(false),
            ..Default::default()
        };
        row.traits = derive_traits(identity, None, row.user, CUTOFF);
    }
    let (proposals, _) = run(&rows);
    assert_eq!(proposals.len(), 1);
    let rule = JoinRule::parse("no_username+promo_name", CUTOFF).unwrap();
    assert_eq!(proposals[0].rule, rule);
    assert!(!rule.needs_profile());
    assert!(rule.identity_matches(&rows[0].traits));
    assert_eq!(activation_support(rule, &rows), (5, 1, 0));
    rows[0].traits = derive_traits(JoinIdentity::default(), None, rows[0].user, CUTOFF);
    assert!(run(&rows).0.is_empty());
}

#[test]
fn different_names_with_a_shared_avatar_and_no_links_can_propose_but_a_control_vetoes() {
    use crate::learner_features::Identity;
    use crate::tg::types::User;

    let names = [
        "Amber Rain Fields",
        "Silver Maple Grove",
        "Autumn Clover Lane",
        "Velvet Orchid Isle",
        "Azure Willow Pond",
    ];
    let traits = |user, name: &str| {
        let person = User::from_raw(serde_json::json!({"id":user, "first_name":name}));
        let profile = JoinProfile {
            photo_bucket: Some("1"),
            bio: Some(0),
            channel: Some(0),
            bio_confirmed: Some(false),
            shared_avatar: Some(true),
        };
        derive_traits(Identity::from(&person).join_snapshot(), Some(profile), user, CUTOFF)
    };
    let mut rows = seed(|_| Cohort::Positive);
    for (index, row) in rows.iter_mut().enumerate() {
        row.traits = traits(row.user, names.get(index).copied().unwrap_or("Alice"));
    }
    // Legacy episodes lack a name kind even if the avatar result is known.
    rows.push(anchor_row(42, AT, Cohort::Trusted, Some(true)));
    let (proposals, _) = run(&rows);
    assert_eq!(proposals.len(), 1);
    let rule = JoinRule::parse("latin_words+shared_avatar", CUTOFF).unwrap();
    assert_eq!(proposals[0].rule, rule);
    assert_eq!(proposals[0].group, EvidenceGroup::Moderator);
    assert_eq!(proposals[0].counts.trusted_known, 5);
    assert_eq!(activation_support(rule, &rows), (5, 1, 0));
    rows.last_mut().unwrap().traits = traits(42, "Winter Garden Hill");
    assert_eq!(activation_support(rule, &rows), (5, 1, 1));
    assert!(run(&rows).0.is_empty());
}

#[test]
fn overlaps_include_implication_equivalents_and_logical_subsets() {
    let parse = |key| JoinRule::parse(key, CUTOFF).unwrap();
    for (left, right) in [
        ("bio_ad+has_bio+premium", "bio_ad+premium"),
        ("bio_confirmed+premium", "bio_destination+premium"),
        ("bio_confirmed+has_channel", "bio_destination+has_bio+has_channel"),
        (
            "channel_destination+premium+styled_name",
            "has_channel+premium+styled_name",
        ),
    ] {
        let left = parse(left);
        let right = parse(right);
        assert!(left.overlaps(right), "{left:?} and {right:?}");
        assert!(right.overlaps(left), "{right:?} and {left:?}");
    }
    assert!(!parse("bio_confirmed+premium").overlaps(parse("bio_destination+no_username")));
}

#[test]
fn derives_every_trait_and_uses_the_rule_cutoff_inclusive() {
    let identity = JoinIdentity {
        premium: Some(true),
        script: Some("styled_latin"),
        name_kind: Some("other"),
        styled: Some(true),
        username: Some(false),
    };
    let profile = JoinProfile {
        photo_bucket: Some("1"),
        bio: Some(HAS_BIO | BIO_DEST | BIO_AD),
        channel: Some(HAS_CHANNEL | CHANNEL_DEST),
        bio_confirmed: Some(true),
        shared_avatar: Some(true),
    };
    let rule = JoinRule::parse("new_account+premium+styled_name", 8_000_000_001).unwrap();
    let at_cutoff = derive_traits(identity, Some(profile), 8_000_000_001, rule.cutoff);
    for (member, _) in TRAITS {
        assert_eq!(
            at_cutoff.cells.matches_mask(member.bit()),
            Some(!matches!(
                member,
                Trait::LatinName | Trait::NoAvatar | Trait::LatinCaps | Trait::LatinWords | Trait::PromoName
            ))
        );
    }
    assert_eq!(rule.matches(&at_cutoff), Some(true));
    assert_eq!(
        rule.matches(&derive_traits(identity, Some(profile), CUTOFF, rule.cutoff)),
        Some(false)
    );

    let plain_identity = JoinIdentity {
        script: Some("latin_only"),
        styled: Some(false),
        ..identity
    };
    let no_avatar = JoinProfile {
        photo_bucket: Some("0"),
        shared_avatar: Some(false),
        ..profile
    };
    let no_avatar_rule = JoinRule::parse("latin_name+no_avatar+premium", CUTOFF).unwrap();
    assert_eq!(
        no_avatar_rule.matches(&derive_traits(plain_identity, Some(no_avatar), CUTOFF, CUTOFF)),
        Some(true)
    );
    let rule = JoinRule::parse("bio_destination+premium", CUTOFF).unwrap();
    let unknown = derive_traits(
        JoinIdentity {
            premium: Some(false),
            ..plain_identity
        },
        None,
        CUTOFF,
        rule.cutoff,
    );
    assert_eq!(rule.matches(&unknown), None);
    assert_eq!(unknown.cells.matches_mask(Trait::LatinName.bit()), Some(true));
    let unknown_name = derive_traits(
        JoinIdentity {
            script: Some("unknown"),
            ..identity
        },
        None,
        CUTOFF,
        rule.cutoff,
    );
    assert_eq!(unknown_name.cells.matches_mask(Trait::LatinName.bit()), None);
}

#[test]
fn each_evidence_group_can_propose_without_pooling_support() {
    type ExampleGroup = (EvidenceGroup, fn(i64) -> Cohort);
    let groups: [ExampleGroup; 4] = [
        (EvidenceGroup::Moderator, |_| Cohort::Positive),
        (EvidenceGroup::Verification, |at| Cohort::VerificationRejected { at }),
        (EvidenceGroup::UnstartedTimeout, |at| Cohort::UnstartedTimeout { at }),
        (EvidenceGroup::RaidJoin, |at| Cohort::RaidJoin { at }),
    ];
    for (expected, group) in groups {
        let mut rows = seed(group);
        let (proposals, diagnostics) = run(&rows);
        assert_eq!(diagnostics.passed, 1);
        assert_eq!(proposals.len(), 1);
        let proposal = &proposals[0];
        assert_eq!(proposal.rule.key(), PAIR);
        assert_eq!(proposal.rule.cutoff, CUTOFF);
        assert_eq!(proposal.group, expected);
        let counts = &proposal.counts;
        assert_eq!((counts.accounts, counts.days, counts.lift), (5, 2, 38.5));
        assert_eq!(
            (counts.controls, counts.trusted_known, counts.baseline_known),
            (6, 5, 20)
        );
        let at = rows[0].at;
        rows[0].cohort = if expected == EvidenceGroup::Moderator {
            Cohort::RaidJoin { at }
        } else {
            Cohort::Positive
        };
        assert!(run(&rows).0.is_empty());
    }
}

#[test]
fn each_missing_gate_prevents_proposal() {
    for bad_control in [Cohort::Passer, Cohort::Trusted] {
        let mut rows = seed(|_| Cohort::Positive);
        rows.push(anchor_row(42, AT, bad_control, Some(true)));
        let (proposal, diagnostics) = inspect(&rows, PAIR);
        assert!(proposal.is_none());
        assert_eq!(
            diagnostics,
            Diagnostics {
                g_control: 1,
                ..Default::default()
            }
        );
    }
    for lack_days in [false, true] {
        let mut rows = seed(|_| Cohort::Positive);
        if lack_days {
            for row in &mut rows[..5] {
                row.at = AT;
            }
        } else {
            rows.remove(0);
        }
        let (proposal, diagnostics) = inspect(&rows, PAIR);
        assert!(proposal.is_none());
        assert_eq!(
            diagnostics,
            Diagnostics {
                g_support: 1,
                ..Default::default()
            }
        );
    }
    let mut rows = seed(|_| Cohort::Positive);
    rows.extend((100..200).map(|id| anchor_row(id, AT, Cohort::Positive, Some(false))));
    let (proposal, diagnostics) = inspect(&rows, PAIR);
    assert!(proposal.is_none());
    assert_eq!(
        diagnostics,
        Diagnostics {
            g_lift: 1,
            ..Default::default()
        }
    );

    let mut rows = seed(|_| Cohort::Positive);
    rows.remove(5);
    let (proposal, diagnostics) = inspect(&rows, PAIR);
    assert!(proposal.is_none());
    assert_eq!(
        diagnostics,
        Diagnostics {
            g_baseline: 1,
            ..Default::default()
        }
    );

    let mut rows = seed(|_| Cohort::Positive);
    rows.extend((100..129).map(|id| anchor_row(id, AT, Cohort::Baseline, Some(false))));
    rows.push(anchor_row(130, AT, Cohort::Baseline, Some(true)));
    let (proposal, diagnostics) = inspect(&rows, PAIR);
    assert!(proposal.is_none());
    assert_eq!(
        diagnostics,
        Diagnostics {
            g_baseline: 1,
            ..Default::default()
        }
    ); // Exactly 2%.

    let mut rows = seed(|_| Cohort::Positive);
    rows.remove(25);
    let (proposal, diagnostics) = inspect(&rows, PAIR);
    assert!(proposal.is_none());
    assert_eq!(
        diagnostics,
        Diagnostics {
            g_trusted: 1,
            ..Default::default()
        }
    );
}

#[test]
fn unknown_profiles_do_not_count_and_known_controls_count_once_per_account() {
    let mut rows = seed(|_| Cohort::Positive);
    rows.push(anchor_row(42, AT, Cohort::Baseline, None));
    rows.push(anchor_row(43, AT, Cohort::Positive, None));
    rows.push(anchor_row(44, AT, Cohort::Passer, None));
    rows.push(Episode {
        chat: OTHER_CHAT,
        ..anchor_row(31, AT + 1, Cohort::Passer, Some(false))
    });
    rows.push(Episode {
        chat: OTHER_CHAT,
        ..anchor_row(31, AT + 2, Cohort::Trusted, Some(false))
    });
    rows.push(Episode {
        chat: OTHER_CHAT,
        ..anchor_row(31, AT + 3, Cohort::Passer, Some(false))
    });
    rows.push(anchor_row(41, AT + 1, Cohort::Trusted, None));
    let (proposal, _) = inspect(&rows, PAIR);
    let counts = proposal.unwrap().counts;
    assert_eq!(
        (
            counts.baseline_known,
            counts.evidence_known,
            counts.controls,
            counts.trusted_known
        ),
        (20, 5, 6, 5)
    );
}

#[test]
fn any_known_passer_or_trusted_hit_vetoes_despite_a_newer_miss() {
    for cohort in [Cohort::Passer, Cohort::Trusted] {
        let mut rows = seed(|_| Cohort::Positive);
        rows.push(Episode {
            chat: OTHER_CHAT,
            ..anchor_row(41, AT - 19 * DAY, cohort, Some(true))
        });
        let (proposal, diagnostics) = inspect(&rows, PAIR);
        assert!(proposal.is_none());
        assert_eq!(diagnostics.g_control, 1);
    }
}

#[test]
fn modifier_only_triple_needs_ten_accounts_three_days_and_lift_five() {
    let modifier_row = |id, at, cohort, hit| Episode {
        traits: derive_traits(
            JoinIdentity {
                premium: Some(hit),
                styled: Some(hit),
                username: Some(!hit),
                ..Default::default()
            },
            None,
            id,
            CUTOFF,
        ),
        ..anchor_row(id, at, cohort, None)
    };
    let seed_modifiers = || {
        (1..=10)
            .map(|id| modifier_row(id, AT + (id % 3) * DAY, Cohort::Positive, true))
            .chain((11..=30).map(|id| modifier_row(id, AT, Cohort::Baseline, false)))
            .chain((31..=35).map(|id| modifier_row(id, AT, Cohort::Trusted, false)))
            .collect::<Vec<_>>()
    };
    let rows = seed_modifiers();
    assert_eq!(run(&rows).0[0].rule.key(), MODIFIERS);
    assert_eq!(run(&rows).0.len(), 1);
    assert!(run(&rows[1..]).0.is_empty());
    let mut short = seed_modifiers();
    for row in &mut short[..10] {
        row.at = AT + (row.user % 2) * DAY;
    }
    assert!(run(&short).0.is_empty());

    let mut weak = seed_modifiers();
    weak.extend((100..200).map(|id| modifier_row(id, AT, Cohort::Positive, false)));
    let diagnostics = inspect(&weak, MODIFIERS).1;
    let lift = smoothed_frequency(10, 110) / smoothed_frequency(0, 20);
    assert!((MIN_LIFT..MODIFIER_LIFT).contains(&lift));
    assert_eq!(diagnostics.g_lift, 1);
    assert!(run(&weak).0.is_empty());
}

#[test]
fn pair_beats_qualifying_supersets_and_existing_rule_keys_cannot_be_recreated() {
    let mut rows = seed(|_| Cohort::Positive);
    for row in &mut rows {
        let positive = row.cohort == Cohort::Positive;
        row.traits = derive_traits(
            JoinIdentity {
                premium: Some(true),
                script: Some(if positive { "styled_latin" } else { "cjk" }),
                styled: Some(positive),
                ..Default::default()
            },
            Some(JoinProfile {
                photo_bucket: Some("1"),
                shared_avatar: Some(positive),
                ..Default::default()
            }),
            row.user,
            CUTOFF,
        );
    }
    rows.push(Episode {
        traits: derive_traits(
            JoinIdentity {
                premium: Some(false),
                script: Some("styled_latin"),
                styled: Some(true),
                ..Default::default()
            },
            Some(JoinProfile {
                photo_bucket: Some("1"),
                shared_avatar: Some(true),
                ..Default::default()
            }),
            42,
            CUTOFF,
        ),
        ..anchor_row(42, AT, Cohort::Passer, Some(true))
    });
    let (created, diagnostics) = run(&rows);
    assert_eq!(diagnostics.passed, 2);
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].rule.key(), PAIR);

    let existing = HashSet::from([created[0].rule.key()]);
    let live = [created[0].rule];
    assert!(mine(&rows, CUTOFF, &existing, &live, &BTreeMap::new()).0.is_empty());
    let existing_triple = [JoinRule::parse("premium+shared_avatar+styled_name", CUTOFF).unwrap()];
    assert!(
        mine(&rows, CUTOFF, &HashSet::new(), &existing_triple, &BTreeMap::new())
            .0
            .is_empty()
    );

    // An old disabled pair cannot be recreated, but it does not reserve its supersets.
    let (remaining, _) = mine(&rows, CUTOFF, &existing, &[], &BTreeMap::new());
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].rule.key(), "premium+shared_avatar+styled_name");
}

#[test]
fn selects_at_most_three_rules_in_evidence_priority_order() {
    let plain_identity = JoinIdentity {
        premium: Some(false),
        script: Some("cjk"),
        name_kind: Some("other"),
        styled: Some(false),
        username: Some(true),
    };
    let plain_profile = JoinProfile {
        photo_bucket: Some("1"),
        bio: Some(0),
        channel: Some(0),
        bio_confirmed: Some(false),
        shared_avatar: Some(false),
    };
    let mut rows: Vec<_> = seed(|_| Cohort::Positive)
        .into_iter()
        .skip(5)
        .map(|row| Episode {
            traits: derive_traits(plain_identity, Some(plain_profile), row.user, CUTOFF),
            ..row
        })
        .collect();
    let groups = [
        (
            JoinIdentity {
                script: Some("styled_latin"),
                styled: Some(true),
                ..plain_identity
            },
            JoinProfile {
                bio: Some(HAS_BIO | BIO_AD),
                ..plain_profile
            },
            5,
        ),
        (
            JoinIdentity {
                username: Some(false),
                ..plain_identity
            },
            JoinProfile {
                bio: Some(HAS_BIO | BIO_DEST),
                bio_confirmed: Some(true),
                ..plain_profile
            },
            6,
        ),
        (
            JoinIdentity {
                premium: Some(true),
                ..plain_identity
            },
            JoinProfile {
                bio: Some(HAS_BIO | BIO_DEST),
                ..plain_profile
            },
            7,
        ),
        (
            JoinIdentity {
                script: Some("latin_only"),
                ..plain_identity
            },
            JoinProfile {
                channel: Some(HAS_CHANNEL | CHANNEL_DEST),
                ..plain_profile
            },
            8,
        ),
    ];
    for (index, (identity, profile, count)) in groups.into_iter().enumerate().rev() {
        for offset in 0..count {
            let at = AT + (offset % 2) * DAY;
            let user = 100 + index as i64 * 10 + offset;
            let cohort = match EvidenceGroup::ALL[index] {
                EvidenceGroup::Moderator => Cohort::Positive,
                EvidenceGroup::Verification => Cohort::VerificationRejected { at },
                EvidenceGroup::UnstartedTimeout => Cohort::UnstartedTimeout { at },
                EvidenceGroup::RaidJoin => Cohort::RaidJoin { at },
            };
            rows.push(Episode {
                chat: CHAT,
                user,
                at,
                cohort,
                veto_only_passer: false,
                traits: derive_traits(identity, Some(profile), user, CUTOFF),
            });
        }
    }
    let (proposals, diagnostics) = run(&rows);
    let groups: Vec<_> = proposals.iter().map(|proposal| proposal.group).collect();
    assert_eq!(groups, EvidenceGroup::ALL[..3]);
    assert_eq!(proposals[1].rule.key(), "bio_confirmed+no_username");
    assert_eq!(diagnostics.passed, 5);

    let live = [JoinRule::parse("bio_confirmed+bio_destination+no_username", CUTOFF).unwrap()];
    let (proposals, _) = mine(&rows, CUTOFF, &HashSet::new(), &live, &BTreeMap::new());
    let groups: Vec<_> = proposals.iter().map(|proposal| proposal.group).collect();
    assert_eq!(
        groups,
        [
            EvidenceGroup::Moderator,
            EvidenceGroup::UnstartedTimeout,
            EvidenceGroup::RaidJoin
        ]
    );
}
