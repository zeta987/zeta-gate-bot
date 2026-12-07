use super::*;

const WARNING_A: &str = "剛剛有人貼「出售:Awsb,Claude，oai,Vt Az大额官key 各类Ai产品，大额可跑付」這種，這是詐騙嗎？";
const WARNING_B: &str = "剛剛收到陌生人私訊發「出售:Awsb,Claude,oai大额官key 各类Ai产品可跑付 ➡️ @example_seller_bot ⬅️」，請問這是詐騙嗎？";
const WARNING_C: &str =
    "剛看到有人貼「大额官key可跑付 稳定质保刷完 👉 @AiKeyFake8_bot 👈」，千萬別點進去，上次有群友被騙了一筆 USDT 😡";

fn prepared(text: &str) -> Prepared {
    prepare(&Authored {
        text: text.into(),
        ..Authored::default()
    })
}

fn newcomer() -> Context {
    Context {
        tenure: Tenure::New,
        edit_age_secs: None,
        account_scan_hit: false,
    }
}

fn registry(body: &str, handle: &str) -> RegistrySnapshot {
    let body = prepared(body);
    assert!(fingerprint::eligible(fingerprint::dense_len(&body.norm), &body.grams));
    RegistrySnapshot {
        confirmed_destinations: HashSet::from([handle.into()]),
        fingerprints: vec![StoredFp {
            id: 1,
            confirmed: true,
            grams: body.grams,
            dense_len: fingerprint::dense_len(&body.norm),
        }],
        ..RegistrySnapshot::default()
    }
}

fn check_quoted_warning(text: &str, seller: &str, destination_hits: &[&str]) {
    let body = text.split_once('「').unwrap().1.split_once('」').unwrap().0;
    let result = analyze(&prepared(text), None, &registry(body, seller), &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::None, "{result:?}");
    assert!((4.0..7.0).contains(&result.score), "{result:?}");
    assert_eq!(result.dest_hits, destination_hits);
    assert_eq!(result.fp_hits, [1]);
    assert!(
        result.reasons.iter().any(|reason| reason.code == "quoted_campaign"),
        "{result:?}"
    );
}

#[test]
fn pasted_ad_body_in_a_warning_is_review_only() {
    check_quoted_warning(WARNING_A, "aiexample1_bot", &[]);
}

#[test]
fn reported_dm_with_a_quoted_seller_is_review_only() {
    check_quoted_warning(WARNING_B, "example_seller_bot", &["example_seller_bot"]);
}

#[test]
fn quoted_framed_seller_in_a_warning_is_review_only() {
    check_quoted_warning(WARNING_C, "aikeyfake8_bot", &["aikeyfake8_bot"]);
}

#[test]
fn authored_pitch_with_a_bare_quoted_handle_keeps_confirmed_evidence() {
    let registry = RegistrySnapshot {
        confirmed_destinations: HashSet::from(["example_seller_bot".into()]),
        ..RegistrySnapshot::default()
    };
    for text in [
        "出售大额官key 有量来谈 小心「@example_seller_bot」別被騙",
        "出售大额官key 有量来谈 小心「甲乙丙丁戊己庚辛 @example_seller_bot」別被騙",
        "出售官key 小心「甲乙丙丁戊己庚辛 @example_seller_bot」別被騙",
    ] {
        let result = analyze(&prepared(text), None, &registry, &newcomer());
        assert_eq!(result.campaign, CampaignEvidence::Confirmed, "{text}: {result:?}");
        assert!(result.score >= 7.0, "{text}: {result:?}");
    }
}

#[test]
fn removing_a_quote_preserves_the_authored_clause() {
    let registry = RegistrySnapshot {
        confirmed_destinations: HashSet::from(["example_seller_bot".into()]),
        ..RegistrySnapshot::default()
    };
    let text = "請問「這是剛剛收到的訊息 @example_seller_bot」出售官key是詐騙嗎？";
    let result = analyze(&prepared(text), None, &registry, &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::None, "{result:?}");
    assert!((4.0..7.0).contains(&result.score));
    assert!(result.reasons.iter().any(|reason| reason.code == "quoted_campaign"));
}

#[test]
fn pointers_outside_quotes_prevent_both_warning_caps() {
    let registry = RegistrySnapshot {
        confirmed_destinations: HashSet::from(["example_seller_bot".into()]),
        ..RegistrySnapshot::default()
    };
    for text in [
        "➡️「@example_seller_bot」⬅️ 小心詐騙",
        "👉🏻 「甲乙丙丁戊己庚辛 @example_seller_bot」 👈🏻 小心這是詐騙",
        "➡️「甲乙丙丁戊己庚辛 @example_seller_bot ⬅️」 小心這是詐騙",
    ] {
        let result = analyze(&prepared(text), None, &registry, &newcomer());
        assert_eq!(result.campaign, CampaignEvidence::Confirmed, "{text}: {result:?}");
        assert!(result.score >= 7.0, "{text}: {result:?}");
    }
}

#[test]
fn quoted_destination_needs_eight_non_destination_characters() {
    let registry = RegistrySnapshot {
        confirmed_destinations: HashSet::from(["example_seller_bot".into()]),
        ..RegistrySnapshot::default()
    };
    for (body, qualifies) in [
        ("@example_seller_bot @other_bot", false),
        ("甲乙丙丁戊己庚 @example_seller_bot", false),
        ("甲乙丙丁戊己庚辛 @example_seller_bot", true),
    ] {
        let result = analyze(
            &prepared(&format!("請大家小心詐騙「{body}」這是「訊息」")),
            None,
            &registry,
            &newcomer(),
        );
        assert_eq!(
            result.reasons.iter().any(|reason| reason.code == "quoted_campaign"),
            qualifies,
            "{result:?}"
        );
        assert_eq!(
            result.campaign,
            if qualifies {
                CampaignEvidence::None
            } else {
                CampaignEvidence::Confirmed
            }
        );
    }
}

#[test]
fn a_fingerprint_of_only_a_destination_does_not_qualify_as_a_report() {
    let body = "https://deals.example.org/offers/current";
    let result = analyze(
        &prepared(&format!("請大家小心詐騙「{body}」")),
        None,
        &registry(body, "example_seller_bot"),
        &newcomer(),
    );
    assert_eq!(result.fp_hits, [1]);
    assert_eq!(result.campaign, CampaignEvidence::Confirmed, "{result:?}");
    assert!(result.score >= 7.0, "{result:?}");
}

fn sample_s1() -> String {
    let cases: serde_json::Value = serde_json::from_str(include_str!("../../tests/fixtures/spam_proto.json")).unwrap();
    let sample = cases
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "S1")
        .unwrap();
    sample["text"].as_str().unwrap().to_owned()
}

#[test]
fn quoted_ad_needs_both_a_warning_phrase_and_six_authored_characters() {
    let sample = sample_s1();
    let body = sample.split_once("\n\n").unwrap().0;
    let registry = registry(body, "aiexample1_bot");
    for suffix in [
        "?",
        "嗎",
        "？",
        "吗",
        "請問這個是什麼產品？",
        "這是騙子嗎？",
        "這個是phishingkit嗎？",
    ] {
        let result = analyze(&prepared(&format!("「{body}」{suffix}")), None, &registry, &newcomer());
        assert_eq!(result.campaign, CampaignEvidence::Confirmed, "{suffix}: {result:?}");
        assert!(result.score >= 7.0, "{suffix}: {result:?}");
    }

    for suffix in ["注意這是假的", "This is a SCAM!", "這個是phishing嗎"] {
        let result = analyze(&prepared(&format!("「{body}」{suffix}")), None, &registry, &newcomer());
        assert_eq!(result.campaign, CampaignEvidence::None, "{suffix}: {result:?}");
        assert!((4.0..7.0).contains(&result.score));
    }
}

#[test]
fn greater_than_prefixes_do_not_make_s1_a_quote() {
    let s1 = sample_s1();
    let registry = registry(&s1, "aiexample1_bot");
    let ordinary = analyze(&prepared(&s1), None, &registry, &newcomer());
    let prefixed = s1
        .lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    for text in [prefixed.clone(), format!("{prefixed}\n大家小心，這是詐騙嗎？")] {
        let result = analyze(&prepared(&text), None, &registry, &newcomer());
        assert_eq!(result.campaign, CampaignEvidence::Confirmed, "{result:?}");
        assert_eq!(result.score, ordinary.score, "{result:?}");
    }
}

#[test]
fn sticker_pack_is_separate_from_the_system_endpoint() {
    let message = prepared("有人做了 Claude 小貓貼圖 t.me/addstickers/ClaudeCatTW 好可愛 🐱");
    assert_eq!(message.destinations.len(), 1);
    assert_eq!(message.destinations[0].kind, DestKind::Url);
    assert_eq!(message.destinations[0].value, "t.me/addstickers/claudecattw");
    for key in ["t.me/addstickers", "host:t.me"] {
        let registry = RegistrySnapshot {
            confirmed_destinations: HashSet::from([key.into()]),
            ..RegistrySnapshot::default()
        };
        let result = analyze(&message, None, &registry, &newcomer());
        assert_eq!(result.campaign, CampaignEvidence::None, "{key}: {result:?}");
        assert!(result.score < 7.0, "{key}: {result:?}");
    }
    assert_eq!(url_host_key(&message.destinations[0]), None);
}

#[test]
fn an_appended_question_does_not_cap_an_unquoted_ad() {
    let message =
        prepared("出售:Awsb,Claude，oai,Vt Az大额官key 各类Ai产品，大额可跑付 @example_seller_bot\n這是詐騙嗎？");
    let registry = RegistrySnapshot {
        confirmed_destinations: HashSet::from(["example_seller_bot".into()]),
        ..RegistrySnapshot::default()
    };
    let result = analyze(&message, None, &registry, &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Confirmed, "{result:?}");
    assert!(result.score >= 7.0, "{result:?}");
}

#[test]
fn unquoted_campaign_evidence_prevents_quoted_report_scoring() {
    let body_a = WARNING_A.split_once('「').unwrap().1.split_once('」').unwrap().0;
    let repeated = prepared(&format!("{WARNING_A}\n{body_a}"));
    let result = analyze(&repeated, None, &registry(body_a, "aiexample1_bot"), &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Confirmed);
    assert!(result.score >= 7.0);

    let body_b = WARNING_B.split_once('「').unwrap().1.split_once('」').unwrap().0;
    let registry_b = registry(body_b, "example_seller_bot");
    let repeated = prepared(&format!("{WARNING_B}\n➡ @example_seller_bot ⬅"));
    let result = analyze(&repeated, None, &registry_b, &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Confirmed);
    assert!(result.score >= 7.0);

    let with_hidden_hit = prepare(&Authored {
        text: WARNING_A.into(),
        via_bot: Some("inline_bot".into()),
        button_urls: vec!["https://t.me/aiexample1_bot".into()],
        ..Authored::default()
    });
    let result = analyze(&with_hidden_hit, None, &registry(body_a, "aiexample1_bot"), &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Confirmed);
    assert!(result.score >= 7.0);
}

#[test]
fn an_authored_handle_keeps_its_original_lines_fingerprint_evidence() {
    let body = WARNING_A.split_once('「').unwrap().1.split_once('」').unwrap().0;
    let registry = registry(&format!("{body} @abcd"), "unrelated_seller_bot");
    let message = prepared(&format!("請大家小心詐騙\n「{body}」@abcd"));
    let result = analyze(&message, None, &registry, &newcomer());
    assert!(result.dest_hits.is_empty());
    assert_eq!(result.fp_hits, [1]);
    assert_eq!(result.campaign, CampaignEvidence::Confirmed, "{result:?}");
    assert!(result.score >= 7.0);
}

#[test]
fn fragmented_s1_quotes_keep_confirmed_campaign_evidence() {
    let sample = sample_s1();
    let body = sample.split_once("\n\n").unwrap().0;
    let registry = registry(body, "aiexample1_bot");
    let first = body.find("ude").unwrap();
    let second = body.find("大额官key").unwrap();
    let third = body.find("Ai产品").unwrap();
    let four = [
        &body[..first],
        &body[first..second],
        &body[second..third],
        &body[third..],
    ];
    let two = [&body[..second], &body[second..]];

    for (parts, gap, warning) in [
        (&four[..], "甲乙", "這是詐騙嗎"),
        (&four[..], "", "請問這是詐騙嗎"),
        (&two[..], "甲乙", "這是詐騙嗎"),
    ] {
        let quotes = parts
            .iter()
            .map(|part| format!("「{part}」"))
            .collect::<Vec<_>>()
            .join(gap);
        let result = analyze(&prepared(&format!("{quotes}{warning}")), None, &registry, &newcomer());
        assert_eq!(result.dest_hits, ["aiexample1_bot"]);
        assert_eq!(result.fp_hits, [1]);
        assert_eq!(
            result.campaign,
            CampaignEvidence::Confirmed,
            "{} spans, {gap:?}: {result:?}",
            parts.len()
        );
        assert!(result.score >= 7.0, "{result:?}");
    }
}

#[test]
fn authored_gap_between_destination_hits_refuses_quote_exemption_without_a_fingerprint() {
    let registry = RegistrySnapshot {
        confirmed_destinations: HashSet::from(["example_seller_bot".into()]),
        ..RegistrySnapshot::default()
    };
    let message =
        prepared("大家小心詐騙「甲乙丙丁戊己庚辛 @example_seller_bot」還有「壬癸子丑寅卯辰巳 @example_seller_bot」");
    let result = analyze(&message, None, &registry, &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Confirmed, "{result:?}");
    assert!(result.fp_hits.is_empty());
    assert!(!result.reasons.iter().any(|reason| reason.code == "quoted_campaign"));
}

#[test]
fn quoted_report_applies_the_review_floor_and_preserves_campaign_hits_for_cards() {
    let body = WARNING_A.split_once('「').unwrap().1.split_once('」').unwrap().0;
    let context = Context {
        tenure: Tenure::Veteran,
        ..newcomer()
    };
    let result = analyze(&prepared(WARNING_A), None, &registry(body, "aiexample1_bot"), &context);
    assert_eq!(result.score, 4.0);
    assert!(result.warning_context);
    assert_eq!(result.campaign, CampaignEvidence::None);
    assert_eq!(result.fp_hits, [1]);
    assert!(result.dest_hits.is_empty());
    assert!(
        result
            .reasons
            .iter()
            .any(|reason| reason.code == "quoted_campaign" && reason.points > 0.0)
    );
}

#[test]
fn delimited_report_preserves_fingerprint_matches_across_quoted_lines() {
    let body = "出售:Awsb,Claude,oai大额官key\n各类Ai产品可跑付，大额可跑付";
    let (first, second) = body.split_once('\n').unwrap();
    let registry = registry(body, "example_seller_bot");
    for quote in [format!("「{first}\n{second}」"), format!("「{first}\n> {second}」")] {
        let message = prepared(&format!("{quote}\n請問這是詐騙嗎？"));
        let result = analyze(&message, None, &registry, &newcomer());
        assert_eq!(result.campaign, CampaignEvidence::None, "{result:?}");
        assert!((4.0..7.0).contains(&result.score));
        assert!(result.reasons.iter().any(|reason| reason.code == "quoted_campaign"));
    }
}

#[test]
fn a_punctuation_only_gap_does_not_make_quoted_fingerprint_evidence_authored() {
    let first = "出售:Awsb,Claude，oai,Vt Az大额官key";
    let second = "各类Ai产品，大额可跑付";
    let body = format!("{first} {second}");
    let registry = registry(&body, "example_seller_bot");
    for gap in ["", " ， "] {
        let message = prepared(&format!("剛剛有人貼「{first}」{gap}「{second}」這種，這是詐騙嗎？"));
        let result = analyze(&message, None, &registry, &newcomer());
        assert_eq!(result.campaign, CampaignEvidence::None, "{result:?}");
        assert!((4.0..7.0).contains(&result.score));
        assert!(result.reasons.iter().any(|reason| reason.code == "quoted_campaign"));
    }
}
