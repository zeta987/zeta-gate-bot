use serde::Deserialize;
use zeta_gate::model::{Authored, TextEntity};
use zeta_gate::spam::{
    CampaignEvidence, Context, DestKind, Prepared, RegistrySnapshot, StoredFp, Tenure, analyze, fingerprint_variants,
    prepare, prepare_with_origin, url_host_key,
};

#[derive(Deserialize)]
struct Case {
    name: String,
    text: String,
    score: f32,
    categories: Vec<String>,
}

fn cases() -> Vec<Case> {
    serde_json::from_str(include_str!("fixtures/spam_proto.json")).unwrap()
}

fn auth(text: &str) -> Authored {
    Authored {
        text: text.into(),
        ..Authored::default()
    }
}

fn newcomer() -> Context {
    Context {
        tenure: Tenure::New,
        edit_age_secs: None,
        account_scan_hit: false,
    }
}

fn confirmed_handle() -> RegistrySnapshot {
    let mut registry = RegistrySnapshot::default();
    registry.confirmed_destinations.insert("aiexample1_bot".into());
    registry
}

#[test]
fn matches_the_python_lexicon_table() {
    for case in cases() {
        let result = analyze(
            &prepare(&auth(&case.text)),
            None,
            &RegistrySnapshot::default(),
            &newcomer(),
        );
        assert!(
            (result.lexicon - case.score).abs() <= 0.01,
            "{}: {:?}",
            case.name,
            result
        );
        assert_eq!(result.categories, case.categories, "{}", case.name);
        if case.name.starts_with("neg_") || case.name.starts_with("hn_") || case.name.starts_with("buy_") {
            if case.name == "buy_B7" {
                // The prototype gives this retrospective report 7.5 lexicon points.
                assert_eq!(result.score, 6.0);
            } else {
                assert!(result.score < 4.0, "{}: {:?}", case.name, result);
            }
        }
    }
}

#[test]
fn owner_samples_reach_review_and_confirmed_action_thresholds() {
    let context = newcomer();
    for case in cases().into_iter().take(3) {
        let prepared = prepare(&auth(&case.text));
        let empty = analyze(&prepared, None, &RegistrySnapshot::default(), &context);
        let confirmed = analyze(&prepared, None, &confirmed_handle(), &context);
        assert!(empty.score >= 4.0, "{}: {:?}", case.name, empty);
        assert!(confirmed.score >= 7.0, "{}: {:?}", case.name, confirmed);
        assert_eq!(empty.campaign, CampaignEvidence::None);
        assert_eq!(confirmed.campaign, CampaignEvidence::Confirmed);
        assert_eq!(confirmed.dest_hits, ["aiexample1_bot"]);
        println!(
            "{} lexicon {:.1}, empty {:.1}, confirmed {:.1}",
            case.name, empty.lexicon, empty.score, confirmed.score
        );
    }
}

#[test]
fn rotating_tail_matches_a_confirmed_variant_but_other_offer_does_not() {
    let samples: Vec<_> = cases().iter().take(3).map(|case| prepare(&auth(&case.text))).collect();
    let registry = RegistrySnapshot {
        fingerprints: fingerprint_variants(&samples[0])
            .into_iter()
            .enumerate()
            .map(|(id, grams)| StoredFp {
                id: id as i64,
                confirmed: true,
                grams,
                dense_len: samples[0].dense_len,
            })
            .collect(),
        ..RegistrySnapshot::default()
    };
    let s3 = analyze(&samples[2], None, &registry, &newcomer());
    assert_eq!(s3.campaign, CampaignEvidence::Confirmed);
    assert!(registry.fingerprints.iter().any(|variant| {
        s3.fp_hits.contains(&variant.id)
            && variant
                .grams
                .iter()
                .all(|hash| samples[2].grams.binary_search(hash).is_ok())
    }));
    let s2 = analyze(&samples[1], None, &registry, &newcomer());
    assert!(s2.fp_hits.is_empty());
    assert_eq!(s2.campaign, CampaignEvidence::None);
}

#[test]
fn fingerprint_cutoff_uses_the_length_that_produces_grams() {
    let body = "甲乙丙丁戊己庚辛壬癸一二三四五六七八九";
    let short = prepare(&auth(body));
    let with_handle = prepare(&auth(&format!("{body}\n➡ @sample_bot ⬅")));
    assert_eq!(short.dense_len, 19);
    assert!(with_handle.dense_len >= 20);
    assert_eq!(short.grams, with_handle.grams);
    let substantive = prepare(&auth(&format!("{body}十")));
    let registry = RegistrySnapshot {
        fingerprints: vec![StoredFp {
            id: 1,
            confirmed: true,
            grams: substantive.grams.clone(),
            dense_len: substantive.dense_len,
        }],
        ..RegistrySnapshot::default()
    };
    assert!(analyze(&short, None, &registry, &newcomer()).fp_hits.is_empty());
    assert!(analyze(&with_handle, None, &registry, &newcomer()).fp_hits.is_empty());
    assert_eq!(analyze(&substantive, None, &registry, &newcomer()).fp_hits, [1]);
}

#[test]
fn rejects_stored_fingerprints_below_either_substance_limit() {
    let prepared = prepare(&auth(
        "A completely ordinary message with enough characters for a fingerprint.",
    ));
    let mut registry = RegistrySnapshot::default();
    for (id, dense_len, gram_count) in [(1, 19, 15), (2, 45, 14), (3, 20, 15)] {
        registry.fingerprints.push(StoredFp {
            id,
            confirmed: true,
            grams: prepared.grams[..gram_count].to_vec(),
            dense_len,
        });
    }
    assert_eq!(analyze(&prepared, None, &registry, &newcomer()).fp_hits, [3]);
}

#[test]
fn rejects_current_fingerprints_with_too_few_distinct_grams() {
    let repetitive_text = "abcdefghijkl mnnnnnnnnnnnnnnnn";
    let repetitive = prepare(&auth(repetitive_text));
    assert!(repetitive.dense_len >= 20);
    assert_eq!(repetitive.grams.len(), 14);
    let varied = prepare(&auth(&format!("{repetitive_text}o")));
    assert_eq!(varied.grams.len(), 15);
    let registry = RegistrySnapshot {
        fingerprints: vec![StoredFp {
            id: 1,
            confirmed: true,
            grams: varied.grams.clone(),
            dense_len: varied.dense_len,
        }],
        ..RegistrySnapshot::default()
    };
    assert!(analyze(&repetitive, None, &registry, &newcomer()).fp_hits.is_empty());
    assert_eq!(analyze(&varied, None, &registry, &newcomer()).fp_hits, [1]);
}

#[test]
fn warning_caps_confirmed_evidence_unless_the_sender_adds_a_cta() {
    let registry = confirmed_handle();
    let warning = "小心 @aiexample1_bot 在出售官key，別上當";
    let result = analyze(&prepare(&auth(warning)), None, &registry, &newcomer());
    assert_eq!(result.score, 6.9);
    assert!(result.warning_context);
    assert_eq!(result.campaign, CampaignEvidence::Confirmed);
    assert_eq!(result.reasons.last().unwrap().code, "warning_cap");
    println!("warning lexicon {:.1}, confirmed {:.1}", result.lexicon, result.score);

    let with_cta = prepare(&auth(&format!("{warning}，联系我")));
    let result = analyze(&with_cta, None, &registry, &newcomer());
    assert!(result.score >= 7.0);
    assert!(!result.warning_context);

    let question = prepare(&auth("這是 @aiexample1_bot 嗎？"));
    let result = analyze(&question, None, &registry, &newcomer());
    assert_eq!(result.score, 6.9);
    assert!(result.warning_context);
}

#[test]
fn warning_cap_does_not_apply_to_a_trailing_line_on_s1() {
    let s1 = cases().into_iter().find(|case| case.name == "S1").unwrap();
    let prepared = prepare(&auth(&format!("{}\n小心騙子", s1.text)));
    let result = analyze(&prepared, None, &confirmed_handle(), &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Confirmed);
    assert!(result.score >= 7.0);
    assert!(!result.warning_context);
}

#[test]
fn warning_cap_requires_proximity_and_an_unframed_destination() {
    let registry = confirmed_handle();
    for (text, eligible) in [
        ("小心\n甲乙丙丁戊己庚辛壬癸一@aiexample1_bot", true),
        ("小心\n甲乙丙丁戊己庚辛壬癸一二@aiexample1_bot", false),
        ("@aiexample1_bot\n小心", false),
        ("小心 👉 @aiexample1_bot 👈", false),
        ("小心 @aiexample1_bot\n甲\n乙\n丙", false),
    ] {
        let result = analyze(&prepare(&auth(text)), None, &registry, &newcomer());
        assert_eq!(result.warning_context, eligible, "{text}: {result:?}");
    }
}

#[test]
fn warning_cap_never_overrides_a_fingerprint_hit() {
    let prepared = prepare(&auth(
        "小心 @aiexample1_bot 在出售官key，別上當。後面的說明足夠長可以建立指紋。",
    ));
    let mut registry = confirmed_handle();
    registry.fingerprints.push(StoredFp {
        id: 1,
        confirmed: false,
        grams: prepared.grams.clone(),
        dense_len: prepared.dense_len,
    });
    let result = analyze(&prepared, None, &registry, &newcomer());
    assert_eq!(result.fp_hits, [1]);
    assert!(result.score >= 7.0);
    assert!(!result.warning_context);
}

#[test]
fn warning_question_requires_a_locatable_destination() {
    let mut authored = auth("請問，這是官方客服嗎？");
    authored.entities.push(TextEntity {
        kind: "text_link".into(),
        offset: "請問，這是".encode_utf16().count(),
        length: "官方客服".encode_utf16().count(),
        url: Some("https://Example.org/Help".into()),
        ..TextEntity::default()
    });
    let mut registry = RegistrySnapshot::default();
    registry.confirmed_destinations.insert("example.org/help".into());
    let prepared = prepare(&authored);
    let mut with_button = auth(&authored.text);
    with_button.via_bot = Some("some_bot".into());
    with_button.button_urls = vec!["https://Example.org/Help".into()];
    assert_eq!(prepared, prepare(&with_button));

    let result = analyze(&prepared, None, &registry, &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Confirmed);
    assert!(!result.warning_context);
    assert_eq!(result.score, 7.0);
}

#[test]
fn exact_url_hits_survive_unrelated_query_parameters() {
    let prepared = prepare(&auth("https://offers.example.org/Current?extra=493&nonce=temporary"));
    let mut registry = RegistrySnapshot::default();
    registry
        .confirmed_destinations
        .insert("offers.example.org/current".into());
    let result = analyze(&prepared, None, &registry, &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Confirmed);
    assert_eq!(result.dest_hits, ["offers.example.org/current"]);
}

#[test]
fn host_registry_hits_keep_the_actual_destination_and_evidence_tier() {
    let prepared = prepare(&auth("https://sub.example.co.uk/another-path"));
    let mut registry = RegistrySnapshot::default();
    let key = "host:example.co.uk";
    assert_eq!(url_host_key(&prepared.destinations[0]).as_deref(), Some(key));
    registry.provisional_destinations.insert(key.into());
    let result = analyze(&prepared, None, &registry, &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Provisional);
    assert_eq!(result.dest_hits, ["sub.example.co.uk/another-path"]);

    registry.confirmed_destinations.insert(key.into());
    let result = analyze(&prepared, None, &registry, &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Confirmed);
    assert_eq!(result.dest_hits, ["sub.example.co.uk/another-path"]);

    for text in [
        "https://other.co.uk/another-path",
        "https://example.co.uk.other.net/another-path",
    ] {
        let result = analyze(&prepare(&auth(text)), None, &registry, &newcomer());
        assert!(result.dest_hits.is_empty());
    }
    registry.confirmed_destinations.insert("host:youtube.com".into());
    let shared = prepare(&auth("https://www.youtube.com/watch?v=VideoOne"));
    assert!(url_host_key(&shared.destinations[0]).is_none());
    assert!(analyze(&shared, None, &registry, &newcomer()).dest_hits.is_empty());
    let hosted = prepare(&auth("https://site.tenant.github.io/info"));
    assert_eq!(
        url_host_key(&hosted.destinations[0]).as_deref(),
        Some("host:tenant.github.io")
    );
}

#[test]
fn warning_proximity_requires_a_visible_registry_hit() {
    let registry = confirmed_handle();
    let prepared = prepare(&auth("小心 @other_person\n甲乙丙丁戊己庚辛壬癸一二\n@aiexample1_bot"));
    let result = analyze(&prepared, None, &registry, &newcomer());
    assert_eq!(result.dest_hits, ["aiexample1_bot"]);
    assert_eq!(result.score, 7.0);
    assert!(!result.warning_context);
}

#[test]
fn hidden_registry_hits_prevent_a_warning_cap_even_with_a_visible_hit() {
    let text = "小心 @aiexample1_bot 另有參考";
    let hidden_url = "https://example.org/Details";
    let mut registry = confirmed_handle();
    registry.confirmed_destinations.insert("example.org/details".into());
    let mut text_link = auth(text);
    text_link.entities.push(TextEntity {
        kind: "text_link".into(),
        offset: "小心 @aiexample1_bot ".encode_utf16().count(),
        length: "另有參考".encode_utf16().count(),
        url: Some(hidden_url.into()),
        ..TextEntity::default()
    });
    let mut button = auth(text);
    button.via_bot = Some("example_bot".into());
    button.button_urls.push(hidden_url.into());
    for authored in [text_link, button] {
        let result = analyze(&prepare(&authored), None, &registry, &newcomer());
        assert_eq!(result.dest_hits, ["aiexample1_bot", "example.org/details"]);
        assert_eq!(result.score, 7.0);
        assert!(!result.warning_context);
    }
}

#[test]
fn a_visible_host_hit_cannot_stand_in_for_a_hidden_url_on_the_same_host() {
    let literal = "bücher.de/Katalog";
    let mut authored = auth(&format!("小心 {literal}"));
    authored.entities.push(TextEntity {
        kind: "url".into(),
        offset: "小心 ".encode_utf16().count(),
        length: literal.encode_utf16().count(),
        ..TextEntity::default()
    });
    let mut registry = RegistrySnapshot::default();
    registry.confirmed_destinations.insert("host:xn--bcher-kva.de".into());
    let visible = analyze(&prepare(&authored), None, &registry, &newcomer());
    assert_eq!(visible.dest_hits, ["xn--bcher-kva.de/katalog"]);
    assert_eq!(visible.score, 6.9);
    assert!(visible.warning_context);

    authored.via_bot = Some("example_bot".into());
    authored.button_urls.push("https://bücher.de/Other".into());
    let hidden = analyze(&prepare(&authored), None, &registry, &newcomer());
    assert_eq!(hidden.dest_hits, ["xn--bcher-kva.de/katalog", "xn--bcher-kva.de/other"]);
    assert_eq!(hidden.score, 7.0);
    assert!(!hidden.warning_context);
}

#[test]
fn warning_visibility_respects_prose_and_authoritative_url_boundaries() {
    let mut registry = confirmed_handle();
    registry.confirmed_destinations.insert("example.org/".into());
    for text in ["小心example.org", "小心 t.me/aiexample1_bot提醒"] {
        let visible = analyze(&prepare(&auth(text)), None, &registry, &newcomer());
        assert_eq!(visible.score, 6.9, "{text}: {visible:?}");
        assert!(visible.warning_context);
    }

    let full_url = "t.me/aiexample1_bot提醒";
    let mut authored = auth(&format!("小心 {full_url}"));
    authored.entities.push(TextEntity {
        kind: "url".into(),
        offset: "小心 ".encode_utf16().count(),
        length: full_url.encode_utf16().count(),
        ..TextEntity::default()
    });
    authored.via_bot = Some("example_bot".into());
    authored.button_urls.push("https://t.me/aiexample1_bot".into());
    let hidden = analyze(&prepare(&authored), None, &registry, &newcomer());
    assert_eq!(hidden.dest_hits, ["aiexample1_bot"]);
    assert_eq!(hidden.score, 7.0);
    assert!(!hidden.warning_context);
}

#[test]
fn warning_visibility_distinguishes_destination_kinds_with_equal_values() {
    let visible_url = "https://docs@t.me/+Review-A";
    let mut authored = auth(&format!("小心 說明 {visible_url}"));
    authored.entities.push(TextEntity {
        kind: "text_link".into(),
        offset: "小心 ".encode_utf16().count(),
        length: "說明".encode_utf16().count(),
        url: Some("https://t.me/+review-a".into()),
        ..TextEntity::default()
    });
    let prepared = prepare(&authored);
    assert_eq!(prepared.destinations[0].kind, DestKind::Tme);
    assert_eq!(prepared.destinations[1].kind, DestKind::Url);
    assert_eq!(prepared.destinations[0].value, prepared.destinations[1].value);
    let mut registry = RegistrySnapshot::default();
    registry.confirmed_destinations.insert("t.me/+review-a".into());
    let result = analyze(&prepared, None, &registry, &newcomer());
    assert_eq!(result.dest_hits.len(), 2);
    assert_eq!(result.score, 7.0);
    assert!(!result.warning_context);
}

#[test]
fn normalizes_unicode_and_keeps_ordinary_cyrillic() {
    let sample = prepare(&auth(
        "ＣＬАＵＤＥ\u{200b} 𝐊ＥＹ\u{fe0f}，大 額 官 key\u{e007f}；москва 🐈 Straẞe 額賣質獨",
    ));
    assert_eq!(sample.norm, "claude key,大 额 官 key;москва 🐈 strasse 额卖质独");
    assert_eq!(sample.dense, "claudekey大额官keyмоскваstrasse额卖质独");
    assert_eq!(sample.dense_len, sample.dense.chars().count());
    let result = analyze(&sample, None, &RegistrySnapshot::default(), &newcomer());
    assert!(result.categories.iter().any(|category| category == "ai_resale"));
}

#[test]
fn score_uses_only_authored_content_and_exact_registry_keys() {
    let mut authored = auth("@аiexample1_bot"); // Cyrillic а.
    authored.forwarded = true;
    let baseline = prepare(&authored);
    authored.quote_text = Some("出售官key @aiexample1_bot".into());
    authored.external_reply_text = Some("👉 @aiexample1_bot 👈 欢迎咨询合作".into());
    let registry = confirmed_handle();
    let prepared = prepare(&authored);
    assert_eq!(prepared, baseline);
    let result = analyze(&prepared, None, &registry, &newcomer());
    assert_eq!(result, analyze(&baseline, None, &registry, &newcomer()));
    assert!(result.dest_hits.is_empty());
    assert_eq!(result.campaign, CampaignEvidence::None);
}

#[test]
fn forwarded_s1_scores_like_a_regular_post() {
    let s1 = cases().into_iter().find(|case| case.name == "S1").unwrap();
    let mut authored = auth(&s1.text);
    let regular = prepare(&authored);
    authored.forwarded = true;
    let forwarded = prepare(&authored);
    assert_eq!(forwarded, regular);
    for (registry, score) in [(RegistrySnapshot::default(), 7.0), (confirmed_handle(), 12.0)] {
        let result = analyze(&forwarded, None, &registry, &newcomer());
        assert_eq!(result, analyze(&regular, None, &registry, &newcomer()));
        assert_eq!(result.score, score);
    }
}

#[test]
fn forward_origin_adds_an_unframed_handle_destination() {
    let mut authored = auth("Forwarded message body");
    assert!(
        prepare_with_origin(&authored, Some("ad_channel"))
            .destinations
            .is_empty()
    );
    authored.forwarded = true;
    let prepared = prepare_with_origin(&authored, Some("ad_channel"));
    assert_eq!(prepared.destinations.len(), 1);
    let origin = &prepared.destinations[0];
    assert_eq!(origin.kind, DestKind::Handle);
    assert_eq!(origin.value, "ad_channel");
    assert!(!origin.is_bot && !origin.framed);
    assert_eq!(prepared.grams, prepare(&authored).grams);

    let mut registry = RegistrySnapshot::default();
    registry.confirmed_destinations.insert("ad_channel".into());
    assert_eq!(
        analyze(&prepared, None, &registry, &newcomer()).dest_hits,
        ["ad_channel"]
    );

    authored.text = "👉 @ad_channel 👈".into();
    assert_eq!(prepare_with_origin(&authored, Some("Ad_Channel")), prepare(&authored));
}

#[test]
fn extracts_original_utf16_entities_and_frames() {
    let mut authored = auth("🎈 👉 contact 👈 and @Some_bot t.me/+AbCdEf");
    authored.entities.push(TextEntity {
        kind: "text_link".into(),
        offset: "🎈 👉 ".encode_utf16().count(),
        length: "contact".len(),
        url: Some("https://EXAMPLE.com/Foo?x=1#z".into()),
        ..TextEntity::default()
    });
    let destinations = prepare(&authored).destinations;
    assert!(
        destinations
            .iter()
            .any(|d| d.kind == DestKind::Url && d.value == "example.com/foo" && d.framed)
    );
    assert!(
        destinations
            .iter()
            .any(|d| d.kind == DestKind::Handle && d.value == "some_bot" && d.is_bot)
    );
    assert!(
        destinations
            .iter()
            .any(|d| d.kind == DestKind::Tme && d.value == "t.me/+AbCdEf")
    );

    let bare = prepare(&auth("詳見https://Example.org/Help，聯絡t.me/Sample_bot。"));
    assert_eq!(bare.destinations[0].value, "example.org/help");
    assert_eq!(bare.destinations[1].value, "sample_bot");
}

#[test]
fn scores_newly_introduced_evidence_only_in_the_edit_window() {
    let base = prepare(&auth("hello"));
    let low = prepare(&auth("@sample"));
    let high = prepare(&auth("出售官key @sample"));
    let registry = RegistrySnapshot::default();
    let mut ctx = newcomer();
    ctx.edit_age_secs = Some(600);
    for (current, prev) in [(&low, &base), (&high, &low), (&high, &base)] {
        let result = analyze(current, Some(prev), &registry, &ctx);
        assert_eq!(result.reasons.iter().filter(|r| r.code == "edit_introduced").count(), 1);
    }
    let has_bonus = |previous: Option<&Prepared>, ctx: &Context| {
        analyze(&high, previous, &registry, ctx)
            .reasons
            .iter()
            .any(|r| r.code == "edit_introduced")
    };
    assert!(!has_bonus(Some(&high), &ctx));
    assert!(!has_bonus(None, &ctx));
    ctx.edit_age_secs = Some(601);
    assert!(!has_bonus(Some(&base), &ctx));
}

#[test]
fn scores_tenure_and_registry_tiers_without_duplicating_each_tier() {
    let prepared = prepare(&auth("出售官key 可跑付 @sample_bot @member_bot @allowed_bot"));
    let mut registry = RegistrySnapshot::default();
    registry.member_handles.insert("member_bot".into());
    registry.allowlist.insert("allowed_bot".into());
    registry
        .confirmed_destinations
        .extend(["member_bot".into(), "allowed_bot".into()]);
    registry.provisional_destinations.insert("sample_bot".into());
    registry.campaign_accounts.insert("sample_bot".into(), 2);
    registry.fingerprints.push(StoredFp {
        id: 1,
        confirmed: false,
        dense_len: prepared.dense_len,
        grams: prepared.grams.clone(),
    });
    let result = analyze(&prepared, None, &registry, &newcomer());
    assert_eq!(result.campaign, CampaignEvidence::Provisional);
    assert_eq!(result.dest_hits, ["sample_bot"]);
    assert_eq!(result.fp_hits, [1]);
    assert_eq!(
        result
            .reasons
            .iter()
            .filter(|reason| reason.points == 3.0 && reason.code != "lexicon")
            .count(),
        1
    );

    registry.confirmed_destinations.insert("sample_bot".into());
    registry.fingerprints[0].confirmed = true;
    let veteran = Context {
        tenure: Tenure::Veteran,
        edit_age_secs: None,
        account_scan_hit: true,
    };
    let result = analyze(&prepared, None, &registry, &veteran);
    assert_eq!(result.campaign, CampaignEvidence::Confirmed);
    assert_eq!(result.reasons.iter().filter(|reason| reason.points == 5.0).count(), 1);
    assert!(
        result
            .reasons
            .iter()
            .any(|reason| reason.code == "tenure_veteran" && reason.points == -2.0)
    );
    assert!(
        result
            .reasons
            .iter()
            .any(|reason| reason.code == "account_scan" && reason.points == 2.0)
    );
    assert_eq!(
        result.score,
        result.reasons.iter().map(|reason| reason.points).sum::<f32>()
    );
}
