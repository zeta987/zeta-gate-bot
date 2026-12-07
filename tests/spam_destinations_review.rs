use zeta_gate::model::{Authored, TextEntity};
use zeta_gate::spam::{DestKind, Destination, prepare};

fn prepare_destinations(text: &str) -> Vec<Destination> {
    prepare(&Authored {
        text: text.into(),
        ..Authored::default()
    })
    .destinations
}

#[test]
fn url_keys_are_lowercased_including_the_path_and_retained_query() {
    let destinations = prepare_destinations(
        "https://Example.test/Offers?preview=1 https://EXAMPLE.test/ofFErS?preview=2 \
         https://WWW.Google.com/Search?q=TargetA https://www.google.com/search?q=targeta",
    );
    assert_eq!(
        destinations
            .iter()
            .map(|dest| (dest.kind, dest.value.as_str()))
            .collect::<Vec<_>>(),
        [
            (DestKind::Url, "example.test/offers"),
            (DestKind::Url, "www.google.com/search?q=targeta")
        ]
    );
}

#[test]
fn telegram_resolve_rejects_domains_outside_the_username_length_limit() {
    let too_long = "a".repeat(40);
    for username in ["ab", &too_long, "abcd提醒"] {
        let url = format!("tg://resolve?domain={username}");
        let destinations = prepare_destinations(&url);
        assert_eq!(destinations.len(), 1);
        assert_eq!(destinations[0].kind, DestKind::Url, "{username}");
        assert_eq!(destinations[0].value, url);
    }

    let max_length = "b".repeat(32);
    let mixed = prepare_destinations(&format!(
        "tg://resolve?Domain=ab&domain=abcd&DOMAIN={too_long}&domain={max_length}"
    ));
    assert_eq!(
        mixed
            .iter()
            .map(|dest| (dest.kind, dest.value.as_str()))
            .collect::<Vec<_>>(),
        [(DestKind::Handle, "abcd"), (DestKind::Handle, max_length.as_str())]
    );
}

#[test]
fn telegram_deep_links_extract_every_valid_case_insensitive_candidate() {
    let destinations = prepare_destinations(
        "tg://resolve?domain=alpha&domain=beta&Domain=%21 tg://resolve?Domain=Example \
         tg://resolve?domain=Review_Bot&DOMAIN=review_bot \
         tg://join?Invite=Ab_C-9&INVITE=ab_C-9&invite=%21 \
         tg://resolve?Domain=%21 tg://join?Invite=",
    );
    assert_eq!(
        destinations
            .iter()
            .map(|dest| (dest.kind, dest.value.as_str(), dest.is_bot))
            .collect::<Vec<_>>(),
        [
            (DestKind::Handle, "alpha", false),
            (DestKind::Handle, "beta", false),
            (DestKind::Handle, "example", false),
            (DestKind::Handle, "review_bot", true),
            (DestKind::Tme, "t.me/+Ab_C-9", false),
            (DestKind::Tme, "t.me/+ab_C-9", false),
            (DestKind::Url, "tg://resolve?domain=%21", false),
            (DestKind::Url, "tg://join?invite=", false),
        ]
    );
}

#[test]
fn telegram_deep_link_candidates_are_extracted_from_entities_and_buttons() {
    let url = "tg://resolve?%44omain=First_Bot&domain=Second_Bot";
    let inputs = [
        Authored {
            text: url.into(),
            entities: vec![TextEntity {
                kind: "url".into(),
                length: url.len(),
                ..TextEntity::default()
            }],
            ..Authored::default()
        },
        Authored {
            text: "contact".into(),
            entities: vec![TextEntity {
                kind: "text_link".into(),
                length: "contact".len(),
                url: Some(url.into()),
                ..TextEntity::default()
            }],
            ..Authored::default()
        },
        Authored {
            via_bot: Some("inline_bot".into()),
            button_urls: vec![url.into()],
            ..Authored::default()
        },
    ];
    for authored in inputs {
        assert_eq!(
            prepare(&authored)
                .destinations
                .iter()
                .map(|dest| (dest.kind, dest.value.as_str()))
                .collect::<Vec<_>>(),
            [(DestKind::Handle, "first_bot"), (DestKind::Handle, "second_bot")]
        );
    }
}

#[test]
fn url_entity_takes_precedence_over_a_shorter_plain_text_match() {
    let complete = "https://t.me/Review_Bot文檔";
    let authored = Authored {
        text: format!("🎈 {complete}"),
        entities: vec![TextEntity {
            kind: "url".into(),
            offset: "🎈 ".encode_utf16().count(),
            length: complete.encode_utf16().count(),
            ..TextEntity::default()
        }],
        ..Authored::default()
    };
    let destinations = prepare(&authored).destinations;
    assert_eq!(destinations.len(), 1);
    assert_eq!(destinations[0].kind, DestKind::Url);
    assert_eq!(destinations[0].value, "t.me/review_bot文檔");
}

#[test]
fn url_keys_preserve_targets_and_discard_tracking() {
    let destinations = prepare_destinations(
        "https://WWW.YouTube.com/watch?v=VideoA&UTM_medium=ad&list=Series&fbclid=abc#clip \
         http://www.youtube.com/watch?list=Series&v=VideoA&si=tracked \
         https://www.youtube.com/watch?v=VideoB&list=Series&feature=share&gclid=abc \
         reader://Example.org/CaseSensitive?z=Upper&a=Lower&utm_campaign=ads#details \
         player://Example.org/CaseSensitive?a=Lower&z=Upper",
    );
    assert!(destinations.iter().all(|destination| destination.kind == DestKind::Url));
    assert_eq!(
        destinations
            .iter()
            .map(|destination| destination.value.as_str())
            .collect::<Vec<_>>(),
        [
            "www.youtube.com/watch?list=series&v=videoa",
            "www.youtube.com/watch?list=series&v=videob",
            "reader://example.org/casesensitive",
            "player://example.org/casesensitive",
        ]
    );
}

#[test]
fn web_url_keys_ignore_non_identity_parameters() {
    let destinations = prepare_destinations(
        "https://shop.example.org/Offer?token=random-one \
         https://shop.example.org/Offer?token=random-two \
         https://shop.example.org/Other?token=random-one \
         https://m.youtube.com/watch?list=Series&v=VideoA&random=1 \
         https://m.youtube.com/watch?v=VideoA&random=2&list=Series \
         https://m.youtube.com/watch?v=VideoB&random=2&list=Series \
         https://docs.google.com/open?id=DocA&random=1 \
         https://docs.google.com/open?id=DocA&random=2 \
         https://docs.google.com/open?id=DocB&random=2",
    );
    assert_eq!(
        destinations
            .iter()
            .map(|destination| destination.value.as_str())
            .collect::<Vec<_>>(),
        [
            "shop.example.org/offer",
            "shop.example.org/other",
            "m.youtube.com/watch?list=series&v=videoa",
            "m.youtube.com/watch?list=series&v=videob",
            "docs.google.com/open?id=doca",
            "docs.google.com/open?id=docb",
        ]
    );
}

#[test]
fn google_search_keys_keep_search_targets_and_drop_noise() {
    let destinations = prepare_destinations(
        "https://www.google.com/search?q=TargetA&random=1 \
         https://www.google.com/search?random=2&q=TargetA \
         https://www.google.com/search?q=TargetB&random=1 \
         https://maps.google.com/maps/search/?api=1&query=Taipei&random=1 \
         https://maps.google.com/maps/search/?query=Taipei&random=2&api=1 \
         https://maps.google.com/maps/search/?api=1&query=Tainan&random=1",
    );
    assert_eq!(
        destinations
            .iter()
            .map(|destination| destination.value.as_str())
            .collect::<Vec<_>>(),
        [
            "www.google.com/search?q=targeta",
            "www.google.com/search?q=targetb",
            "maps.google.com/maps/search/?query=taipei",
            "maps.google.com/maps/search/?query=tainan",
        ]
    );
}

#[test]
fn telegram_url_entities_accept_uncommon_and_internationalized_bare_hosts() {
    let text = "📎 archive.museum/Exhibits bücher.de/Katalog 例子.中国/目錄";
    let labels = ["archive.museum/Exhibits", "bücher.de/Katalog", "例子.中国/目錄"];
    let result = prepare(&Authored {
        text: text.into(),
        entities: labels
            .iter()
            .map(|label| TextEntity {
                kind: "url".into(),
                offset: text[..text.find(label).unwrap()].encode_utf16().count(),
                length: label.encode_utf16().count(),
                ..TextEntity::default()
            })
            .collect(),
        ..Authored::default()
    });
    assert_eq!(
        result
            .destinations
            .iter()
            .map(|destination| (destination.kind, destination.value.as_str()))
            .collect::<Vec<_>>(),
        [
            (DestKind::Url, "archive.museum/exhibits"),
            (DestKind::Url, "xn--bcher-kva.de/katalog"),
            (DestKind::Url, "xn--fsqu00a.xn--fiqs8s/目錄"),
        ]
    );
    assert_eq!(
        prepare_destinations("https://xn--bcher-kva.de/Katalog https://bücher.de/Katalog"),
        [result.destinations[1].clone()]
    );
    assert!(prepare_destinations(text).is_empty());
}

#[test]
fn bare_domains_require_curated_tlds() {
    let destinations = prepare_destinations(
        "config.yaml package.json readme.md main.py archive.zip www.file.jpeg \
         settings.TOML mystery.invalid news.tw popular.SHOP https://mystery.invalid/Example",
    );
    assert_eq!(
        destinations
            .iter()
            .map(|destination| destination.value.as_str())
            .collect::<Vec<_>>(),
        ["news.tw/", "popular.shop/", "mystery.invalid/example"]
    );
}

#[test]
fn telegram_public_username_forms_share_one_handle() {
    for input in [
        "@Review_Bot",
        "t.me/Review_Bot",
        "https://t.me/s/Review_Bot",
        "http://t.me/Review_Bot/123?single",
        "Review_Bot.t.me",
        "https://www.t.me/Review_Bot",
        "https://telegram.me/Review_Bot",
        "https://telegram.dog/Review_Bot",
        "tg://resolve?domain=Review_Bot",
    ] {
        assert_eq!(
            prepare_destinations(input),
            [Destination {
                kind: DestKind::Handle,
                value: "review_bot".into(),
                is_bot: true,
                framed: false,
            }],
            "{input}"
        );
    }
}

#[test]
fn telegram_invites_keep_case_and_other_deep_links_keep_the_scheme() {
    let destinations = prepare_destinations(
        "t.me/+Ab_C-9 t.me/joinchat/Ab_C-9 tg://join?invite=Ab_C-9 \
         t.me/+ab_C-9 tg://user?id=31 tg://user?id=42",
    );
    assert_eq!(
        destinations
            .iter()
            .map(|destination| (destination.kind, destination.value.as_str()))
            .collect::<Vec<_>>(),
        [
            (DestKind::Tme, "t.me/+Ab_C-9"),
            (DestKind::Tme, "t.me/+ab_C-9"),
            (DestKind::Url, "tg://user?id=31"),
            (DestKind::Url, "tg://user?id=42"),
        ]
    );
    assert!(destinations.iter().all(|destination| !destination.is_bot));
}

#[test]
fn raw_telegram_lookalikes_keep_distinct_identities() {
    let destinations = prepare_destinations(
        "https://%74.me/Review_Bot https://ｔ.me/Review_Bot https://t.me/../Review_Bot \
         https://t.me/%52eview_Bot https://t.me.example/Review_Bot \
         https://t.me./Review_Bot reader://t.me/Review_Bot https://t.me/Review_Bot/other",
    );
    assert_eq!(destinations.len(), 8);
    assert!(destinations.iter().all(|destination| destination.kind == DestKind::Url));
}

#[test]
fn text_link_label_and_target_are_both_destinations() {
    let leading = "😀 👉 ";
    let label = "@Shown_Bot";
    let result = prepare(&Authored {
        text: format!("{leading}{label} 👈"),
        entities: vec![TextEntity {
            kind: "text_link".into(),
            offset: leading.encode_utf16().count(),
            length: label.encode_utf16().count(),
            url: Some("https://example.org/Target".into()),
            ..TextEntity::default()
        }],
        ..Authored::default()
    });
    assert_eq!(result.destinations.len(), 2);
    assert!(result.destinations.iter().all(|destination| destination.framed));
    assert!(result.destinations.iter().any(|destination| {
        destination.kind == DestKind::Handle && destination.value == "shown_bot" && destination.is_bot
    }));
    assert!(
        result
            .destinations
            .iter()
            .any(|destination| { destination.kind == DestKind::Url && destination.value == "example.org/target" })
    );
}

#[test]
fn only_inline_bot_buttons_add_destinations_without_frames() {
    let mut authored = Authored {
        text: "@Review_Bot".into(),
        button_urls: vec!["t.me/Review_Bot".into(), "https://example.org/details?x=1".into()],
        ..Authored::default()
    };
    assert_eq!(prepare(&authored).destinations, prepare_destinations("@Review_Bot"));
    authored.via_bot = Some("inline_bot".into());
    let destinations = prepare(&authored).destinations;
    assert_eq!(destinations.len(), 2);
    assert!(destinations.iter().all(|destination| !destination.framed));
    assert_eq!(destinations[1].value, "example.org/details");
}

#[test]
fn frame_recognizes_modifiers_and_zwj_pointer_graphemes() {
    for text in [
        "👉🏻 @Review_Bot 👈🏽",
        "👉🏻\u{200d}👩 @Review_Bot 👩\u{200d}👈🏽",
        "👉🏻\u{200d}👩https://t.me/Review_Bot👩\u{200d}👈🏽",
    ] {
        let destinations = prepare_destinations(text);
        assert_eq!(destinations.len(), 1, "{text}");
        assert_eq!(destinations[0].value, "review_bot", "{text}");
        assert!(destinations[0].framed, "{text}");
    }
    assert!(!prepare_destinations("👉🏻 😀 @Review_Bot 👈🏽")[0].framed);
}
