use crate::config::{LlmMode, ModerationMode, Settings};
use crate::judge::{JudgeOutcome, cuts_for};
use crate::spam::{Analysis, CampaignEvidence, Reason, Tenure};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    None,
    Review,
    DeleteMute(i64),
    Ban,
}

impl Action {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Review => "review",
            Self::DeleteMute(_) => "delete_mute",
            Self::Ban => "ban",
        }
    }

    pub(super) fn enforced(self, mode: ModerationMode) -> bool {
        match mode {
            ModerationMode::Enforce => matches!(self, Self::DeleteMute(_) | Self::Ban),
            ModerationMode::Confirmed => self == Self::Ban,
            ModerationMode::Off | ModerationMode::Shadow => false,
        }
    }
}

/// After the rules and judge run, cap a guarded action only if the chat's mode would enforce it.
/// Any edit or `edit_introduced` reason bypasses the guards, regardless of edit age.
pub(super) fn cap_action(
    proposed: Action,
    enforced_before: bool,
    guard_matches: bool,
    is_edit: bool,
    edit_introduced: bool,
) -> Action {
    if enforced_before && guard_matches && !is_edit && !edit_introduced {
        Action::Review
    } else {
        proposed
    }
}

pub(super) fn young(tenure: Tenure) -> bool {
    matches!(tenure, Tenure::New | Tenure::Recent)
}

/// A destination match or account signal alone is insufficient for an automatic action.
///
/// Scoring records one reason per evidence tier, so a destination match can take the slot for
/// a fingerprint match. `fp_content` checks whether the fingerprint still matches the sender's
/// own text after destinations and quotes are removed.
fn has_promotional_content(analysis: &Analysis) -> bool {
    analysis.fp_content
        || analysis.reasons.iter().any(|reason| {
            matches!(
                reason.code.as_str(),
                "lexicon" | "edit_introduced" | "fp_confirmed" | "fp_provisional"
            )
        })
}

/// Resolve the rule tier before applying a moderation mode or optional judge.
pub fn decide(analysis: &Analysis, tenure: Tenure, recent_actionable: bool) -> Action {
    decide_with(analysis, tenure, recent_actionable, false)
}

pub(super) fn body_edit_fingerprint(analysis: &Analysis, tenure: Tenure, body_edit: bool) -> Option<i64> {
    analysis
        .fp_confirmed_body
        .filter(|_| body_edit && young(tenure) && !analysis.warning_context)
}

pub fn decide_with(analysis: &Analysis, tenure: Tenure, recent_actionable: bool, body_edit: bool) -> Action {
    if body_edit_fingerprint(analysis, tenure, body_edit).is_some() {
        return Action::Ban;
    }
    if !young(tenure) {
        return if analysis.score >= 7.0 {
            Action::Review
        } else {
            Action::None
        };
    }
    let below_review_threshold = analysis.score < 4.0;
    if analysis.warning_context {
        return if below_review_threshold {
            Action::None
        } else {
            Action::Review
        };
    }
    if below_review_threshold {
        return Action::None;
    }
    if !has_promotional_content(analysis) || analysis.reasons.iter().any(|r| r.code == "cloud_offer") {
        return Action::Review;
    }
    if analysis.score >= 7.0 {
        return if analysis.campaign == CampaignEvidence::Confirmed {
            Action::Ban
        } else {
            Action::DeleteMute(86_400)
        };
    }
    if recent_actionable {
        Action::DeleteMute(600)
    } else {
        Action::Review
    }
}

pub(super) fn judge_eligible(analysis: &Analysis, tenure: Tenure) -> bool {
    young(tenure)
        && ((3.0..7.0).contains(&analysis.score)
            || analysis.campaign == CampaignEvidence::Provisional
            || analysis.reasons.iter().any(|reason| reason.code == "edit_introduced"))
}

pub(super) fn apply_judgment(
    mut action: Action,
    analysis: &mut Analysis,
    settings: &Settings,
    outcome: JudgeOutcome,
) -> Action {
    let mode = settings.llm_mode;
    match outcome {
        JudgeOutcome::Verdict { provider, p_spam } if (0.0..=1.0).contains(&p_spam) => {
            analysis.reasons.push(Reason {
                code: "judge".into(),
                points: 0.0,
                evidence: format!("{provider}: {p_spam:.2}"),
            });
            if mode == LlmMode::Assist
                && !analysis.warning_context
                && let Some(cuts) = cuts_for(settings, &provider)
            {
                // Cloud offers need a positive verdict even for a repeat sender.
                if action == Action::Review
                    && p_spam >= cuts.delete
                    && (has_promotional_content(analysis) || analysis.reasons.iter().any(|r| r.code == "cloud_offer"))
                {
                    action = Action::DeleteMute(86_400);
                } else if matches!(action, Action::DeleteMute(86_400))
                    && analysis.campaign == CampaignEvidence::None
                    && p_spam < cuts.review
                {
                    action = Action::Review;
                }
            }
        }
        JudgeOutcome::Refused { provider } => {
            analysis.reasons.push(Reason {
                code: "judge_refused".into(),
                points: 0.0,
                evidence: provider,
            });
            if mode == LlmMode::Assist && action == Action::None {
                action = Action::Review;
            }
        }
        _ => {}
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Authored;
    use crate::spam::{self, Context, Prepared, RegistrySnapshot, StoredFp};
    use crate::tg::extract::authored;
    use serde_json::json;

    const AD_BODY: &str = "Basic package 75 dollars, standard package 120 dollars, premium package 160 dollars";

    #[test]
    fn profile_pointer_reason_does_not_raise_the_rules_tier() {
        let mut analysis = spam::analyze(
            &prepare("⬅️⬅️看这"),
            None,
            &RegistrySnapshot::default(),
            &Context {
                tenure: Tenure::New,
                edit_age_secs: None,
                account_scan_hit: true,
            },
        );
        analysis.add_profile_pointer();

        assert_eq!(analysis.score, 3.0);
        assert_eq!(decide(&analysis, Tenure::New, true), Action::None);
        let reason = analysis.reasons.last().unwrap();
        assert_eq!((reason.code.as_str(), reason.points), ("profile_pointer", 0.0));
    }

    #[test]
    fn guard_caps_only_enforced_actions() {
        for action in [Action::Ban, Action::DeleteMute(600), Action::DeleteMute(86_400)] {
            assert_eq!(cap_action(action, true, true, false, false), Action::Review);
            assert_eq!(cap_action(action, false, true, false, false), action);
            assert_eq!(cap_action(action, true, false, false, false), action);
        }
    }

    #[test]
    fn guards_leave_no_action_and_review_unchanged() {
        for action in [Action::None, Action::Review] {
            assert_eq!(cap_action(action, false, true, false, false), action);
        }
    }

    #[test]
    fn edit_or_edit_introduced_bypasses_guards() {
        for action in [Action::Ban, Action::DeleteMute(600), Action::DeleteMute(86_400)] {
            assert_eq!(cap_action(action, true, true, true, false), action);
            assert_eq!(cap_action(action, true, true, false, true), action);
        }
    }

    fn prepare(text: &str) -> Prepared {
        spam::prepare(&Authored {
            text: text.into(),
            ..Authored::default()
        })
    }

    #[test]
    fn cloud_offer_only_fills_the_review_gap() {
        for text in [
            "現貨 Vertex AI k\u{e01ab}ey，業務諮詢 ➡ @example_seller🎁",
            "供應雲端模型金鑰 @example_seller ← 業\u{fe0b}務詳情🧰",
            "雲端模型 key 現貨供應，按需求提供，業務洽詢 @example_seller",
        ] {
            let current = prepare(text);
            for tenure in [Tenure::New, Tenure::Recent] {
                let ctx = Context {
                    tenure,
                    edit_age_secs: None,
                    account_scan_hit: false,
                };
                let mut registry = RegistrySnapshot::default();
                let offer = spam::analyze(&current, None, &registry, &ctx);
                assert_eq!(offer.categories, ["sell"]);
                assert_eq!(offer.score, 4.0);
                assert!(offer.reasons.iter().any(|r| r.code == "cloud_offer"));
                assert!(judge_eligible(&offer, tenure));
                assert_eq!(decide(&offer, tenure, false), Action::Review);
                assert_eq!(decide(&offer, tenure, true), Action::Review);

                registry.confirmed_destinations.insert("example_seller".into());
                let confirmed = spam::analyze(&current, None, &registry, &ctx);
                assert_eq!(confirmed.score, if tenure == Tenure::New { 7.0 } else { 6.0 });
                assert!(!confirmed.reasons.iter().any(|r| r.code == "cloud_offer"));
                assert_eq!(decide(&confirmed, tenure, false), Action::Review);
            }
        }
    }

    #[test]
    fn confirmed_cloud_offer_body_keeps_its_original_ban_tier() {
        let current = prepare("雲端模型 API key 現貨供應，每週都有不同方案可選\n業務洽詢 @example_seller");
        let registry = RegistrySnapshot {
            confirmed_destinations: ["example_seller".into()].into(),
            fingerprints: fingerprints(&current, true),
            ..RegistrySnapshot::default()
        };
        let ctx = Context {
            tenure: Tenure::New,
            edit_age_secs: None,
            account_scan_hit: false,
        };
        let analysis = spam::analyze(&current, None, &registry, &ctx);
        assert_eq!(analysis.score, 7.0);
        assert!(analysis.fp_content);
        assert_eq!(decide(&analysis, ctx.tenure, false), Action::Ban);
    }

    #[test]
    fn cloud_offer_requires_an_authored_pitch_to_the_visible_non_exempt_handle() {
        let registry = RegistrySnapshot {
            member_handles: ["alice".into()].into(),
            allowlist: ["fixture_helper".into()].into(),
            ..RegistrySnapshot::default()
        };
        let ctx = Context {
            tenure: Tenure::New,
            edit_age_secs: None,
            account_scan_hit: false,
        };
        for text in [
            "請問雲端 API key 有現貨嗎？業務詳情 @example_seller",
            "想買雲端 API key，有現貨的請報價，業務詳情 @example_seller",
            "求雲端 API key 現貨，業務詳情 @example_seller",
            "雲端 API key 現貨多少錢，業務詳情 @example_seller",
            "雲端模型有現貨，業務詳情 @api_key",
            "現貨 API key，業務詳情 @azure_deals",
            "現貨，雲端 API key，@example_seller 這個服務能用嗎",
            "注意！現貨雲端 API key，業務詳情 @example_seller",
            "有人貼了「現貨雲端 API key，業務詳情 @example_seller」",
            "雲端 key 現貨，業務詳情 @alice，抄送 @example_seller",
            "雲端 key 現貨，業務詳情 @fixture_helper，抄送 @example_seller",
            "雲端 key 現貨，業務詳情 t.me/example_seller",
        ] {
            let analysis = spam::analyze(&prepare(text), None, &registry, &ctx);
            assert!(!analysis.reasons.iter().any(|r| r.code == "cloud_offer"), "{text}");
        }
    }

    #[test]
    fn young_contact_card_stays_in_review_after_confirmation() {
        let current = spam::prepare(&authored(&json!({"contact": {
            "first_name": "Ada", "phone_number": "+12025550100", "user_id": 123
        }})));
        let ctx = Context {
            tenure: Tenure::New,
            edit_age_secs: None,
            account_scan_hit: false,
        };
        let mut registry = RegistrySnapshot::default();
        let unconfirmed = spam::analyze(&current, None, &registry, &ctx);
        assert_eq!(unconfirmed.score, 4.0);
        assert_eq!(
            unconfirmed
                .reasons
                .iter()
                .map(|r| (r.code.as_str(), r.points))
                .collect::<Vec<_>>(),
            [("destination", 1.0), ("contact_card", 2.0), ("tenure_new", 1.0)]
        );
        assert_eq!(decide(&unconfirmed, ctx.tenure, false), Action::Review);

        registry.confirmed_destinations.insert("contact:123".into());
        let confirmed = spam::analyze(&current, None, &registry, &ctx);
        assert_eq!(confirmed.score, 9.0);
        assert_eq!(decide(&confirmed, ctx.tenure, false), Action::Review);
    }

    #[test]
    fn contact_promotion_and_confirmed_destinations_contribute_to_the_raw_decision() {
        let current = spam::prepare(&authored(&json!({"contact": {
            "first_name": "出售官key @other_confirmed", "user_id": 123
        }})));
        let ctx = Context {
            tenure: Tenure::New,
            edit_age_secs: None,
            account_scan_hit: false,
        };
        let mut registry = RegistrySnapshot::default();
        registry.confirmed_destinations.insert("other_confirmed".into());

        let unrelated = spam::analyze(&current, None, &registry, &ctx);
        assert_eq!(unrelated.campaign, CampaignEvidence::Confirmed);
        assert!(unrelated.reasons.iter().any(|reason| reason.code == "lexicon"));
        assert_eq!(decide(&unrelated, ctx.tenure, true), Action::Ban);

        registry.confirmed_destinations.insert("contact:123".into());
        let confirmed = spam::analyze(&current, None, &registry, &ctx);
        assert!(
            confirmed
                .reasons
                .iter()
                .any(|reason| { reason.code == "confirmed_dest" && reason.evidence == "other_confirmed" })
        );
        assert_eq!(decide(&confirmed, ctx.tenure, false), Action::Ban);
    }

    #[test]
    fn established_sender_with_confirmed_contact_card_only_reaches_review() {
        let current = spam::prepare(&authored(&json!({"contact": {
            "first_name": "Ada", "phone_number": "+12025550100", "user_id": 123
        }})));
        let ctx = Context {
            tenure: Tenure::Established,
            edit_age_secs: None,
            account_scan_hit: false,
        };
        let mut registry = RegistrySnapshot::default();
        registry.confirmed_destinations.insert("contact:123".into());
        let confirmed = spam::analyze(&current, None, &registry, &ctx);
        assert_eq!(confirmed.score, 8.0);
        assert_eq!(decide(&confirmed, ctx.tenure, false), Action::Review);
    }

    #[test]
    fn poll_solicitation_scores_like_the_same_text_message() {
        let question = "出售 AI 大額官key，可跑付，有量來談，私聊我 @fixture_deals_bot";
        let poll = spam::prepare(&authored(&json!({"poll": {
            "question": question,
            "options": [{"text": "Yes"}, {"text": "No"}]
        }})));
        let text = prepare(&format!("{question}\nYes\nNo"));
        let ctx = Context {
            tenure: Tenure::New,
            edit_age_secs: None,
            account_scan_hit: false,
        };
        let mut registry = RegistrySnapshot::default();
        registry.confirmed_destinations.insert("fixture_deals_bot".into());
        let actual = spam::analyze(&poll, None, &registry, &ctx);
        assert_eq!(actual, spam::analyze(&text, None, &registry, &ctx));
        assert_eq!(decide(&actual, ctx.tenure, false), Action::Ban);
    }

    fn fingerprints(prepared: &Prepared, confirmed: bool) -> Vec<StoredFp> {
        spam::fingerprint_variants(prepared)
            .into_iter()
            .enumerate()
            .map(|(id, grams)| StoredFp {
                id: id as i64,
                confirmed,
                grams,
                dense_len: prepared.dense_len,
            })
            .collect()
    }

    #[test]
    fn destination_only_fingerprint_variants_require_review() {
        for (line, mention) in [
            (
                "https://deals.example.org/offers/current",
                "https://deals.example.org/offers/current 這個靠譜嗎？",
            ),
            ("TG: @example_seller_bot", "@example_seller_bot 靠谱吗？"),
        ] {
            let ad = prepare(&format!("{AD_BODY}\n{line}"));
            let registry = RegistrySnapshot {
                confirmed_destinations: ad
                    .destinations
                    .iter()
                    .flat_map(|destination| {
                        std::iter::once(destination.value.clone()).chain(spam::url_host_key(destination))
                    })
                    .collect(),
                fingerprints: fingerprints(&ad, true),
                ..RegistrySnapshot::default()
            };
            let line_grams = prepare(line).grams;
            let destination_only = registry.fingerprints.iter().find(|fp| fp.grams == line_grams).unwrap();
            let mention = prepare(mention);
            for tenure in [Tenure::New, Tenure::Recent] {
                let analysis = spam::analyze(
                    &mention,
                    None,
                    &registry,
                    &Context {
                        tenure,
                        edit_age_secs: None,
                        account_scan_hit: false,
                    },
                );
                assert_eq!(analysis.campaign, CampaignEvidence::Confirmed);
                assert!(analysis.fp_hits.contains(&destination_only.id), "{line}");
                assert!(!analysis.fp_content, "{line}");
                assert_eq!(decide(&analysis, tenure, false), Action::Review, "{line}");
            }
        }
    }

    #[test]
    fn quoted_fingerprint_with_an_authored_seller_mention_requires_review() {
        let registry = RegistrySnapshot {
            confirmed_destinations: ["example_seller_bot".into()].into(),
            fingerprints: fingerprints(&prepare(AD_BODY), true),
            ..RegistrySnapshot::default()
        };
        let report = prepare(&format!("大家小心 @example_seller_bot 是騙子，他發的是「{AD_BODY}」"));
        for (tenure, score) in [(Tenure::New, 7.0), (Tenure::Recent, 6.0)] {
            let analysis = spam::analyze(
                &report,
                None,
                &registry,
                &Context {
                    tenure,
                    edit_age_secs: None,
                    account_scan_hit: false,
                },
            );
            assert_eq!(
                (analysis.score, analysis.campaign),
                (score, CampaignEvidence::Confirmed)
            );
            assert!(!analysis.warning_context);
            assert!(!analysis.fp_hits.is_empty());
            assert!(!analysis.fp_content);
            assert_eq!(decide(&analysis, tenure, false), Action::Review);
        }
    }

    #[test]
    fn destination_mentions_require_promotional_content_for_automatic_tiers() {
        let mut registry = RegistrySnapshot {
            confirmed_destinations: ["example_seller_bot".into()].into(),
            ..RegistrySnapshot::default()
        };
        let ctx = Context {
            tenure: Tenure::New,
            edit_age_secs: None,
            account_scan_hit: false,
        };
        let mention = prepare("@example_seller_bot 靠谱吗？");
        let bare = spam::analyze(&mention, None, &registry, &ctx);
        assert_eq!((bare.score, bare.campaign), (7.0, CampaignEvidence::Confirmed));
        assert_eq!(decide(&bare, Tenure::New, false), Action::Review);
        assert_eq!(decide(&bare, Tenure::New, true), Action::Review);

        let offer = prepare("出售官key @example_seller_bot");
        let promotional = spam::analyze(&offer, None, &registry, &ctx);
        assert!(promotional.reasons.iter().any(|r| r.code == "lexicon"));
        assert_eq!(decide(&promotional, Tenure::New, false), Action::Ban);

        let edited = spam::analyze(
            &prepare("@example_seller_bot"),
            Some(&prepare("Ordinary earlier post")),
            &registry,
            &Context {
                edit_age_secs: Some(60),
                ..ctx
            },
        );
        assert!(!edited.reasons.iter().any(|r| r.code == "lexicon"));
        assert!(edited.reasons.iter().any(|r| r.code == "edit_introduced"));
        assert_eq!(decide(&edited, Tenure::New, false), Action::Ban);

        registry.provisional_destinations = std::mem::take(&mut registry.confirmed_destinations);
        let bare = spam::analyze(&mention, None, &registry, &ctx);
        assert_eq!((bare.score, bare.campaign), (5.0, CampaignEvidence::Provisional));
        assert_eq!(decide(&bare, Tenure::New, true), Action::Review);
        let promotional = spam::analyze(&offer, None, &registry, &ctx);
        assert!(promotional.score >= 7.0);
        assert_eq!(decide(&promotional, Tenure::New, false), Action::DeleteMute(86_400));
    }

    #[test]
    fn confirmed_fingerprint_below_seven_follows_the_score_tiers_and_warnings() {
        let text = "Basic package 75 dollars, standard package 120 dollars, premium package 160 dollars";
        let prepared = prepare(text);
        let registry = RegistrySnapshot {
            fingerprints: vec![StoredFp {
                id: 1,
                confirmed: true,
                grams: prepared.grams.clone(),
                dense_len: prepared.dense_len,
            }],
            ..RegistrySnapshot::default()
        };
        for (tenure, score) in [(Tenure::New, 6.0), (Tenure::Recent, 5.0)] {
            let ctx = Context {
                tenure,
                edit_age_secs: None,
                account_scan_hit: false,
            };
            let mut analysis = spam::analyze(&prepared, None, &registry, &ctx);
            assert_eq!(
                (analysis.score, analysis.campaign),
                (score, CampaignEvidence::Confirmed)
            );
            assert!(analysis.reasons.iter().any(|r| r.code == "fp_confirmed"));
            // No any-score ban: a confirmed copy below 7 stays in the score tiers.
            assert_eq!(decide(&analysis, tenure, false), Action::Review);
            assert_eq!(decide(&analysis, tenure, true), Action::DeleteMute(600));
            assert_eq!(decide(&analysis, Tenure::Established, true), Action::None);

            analysis.warning_context = true;
            assert_eq!(decide(&analysis, tenure, true), Action::Review);
            let report = prepare(&format!("Scam alert, please be careful.\n「{text}」"));
            let quoted = spam::analyze(&report, None, &registry, &ctx);
            assert!(quoted.reasons.iter().any(|r| r.code == "quoted_campaign"));
            assert_eq!(decide(&quoted, tenure, true), Action::Review);
        }
    }

    #[test]
    fn fingerprint_hit_counts_when_the_confirmed_reason_is_the_destination() {
        // Below the solicitation lexicon, so only the fingerprint marks it as promotional.
        let prepared = prepare(&format!("{AD_BODY}\n@example_seller_bot"));
        let registry = RegistrySnapshot {
            confirmed_destinations: ["example_seller_bot".into()].into(),
            fingerprints: vec![StoredFp {
                id: 7,
                confirmed: true,
                grams: prepared.grams.clone(),
                dense_len: prepared.dense_len,
            }],
            ..RegistrySnapshot::default()
        };
        for (tenure, score) in [(Tenure::New, 7.0), (Tenure::Recent, 6.0)] {
            let analysis = spam::analyze(
                &prepared,
                None,
                &registry,
                &Context {
                    tenure,
                    edit_age_secs: None,
                    account_scan_hit: false,
                },
            );
            assert_eq!(
                (analysis.score, analysis.campaign),
                (score, CampaignEvidence::Confirmed)
            );
            assert_eq!(analysis.fp_hits, vec![7]);
            assert!(analysis.fp_content);
            assert!(analysis.reasons.iter().any(|r| r.code == "confirmed_dest"));
            assert!(!analysis.reasons.iter().any(|r| r.code.starts_with("fp_")));
            assert!(!analysis.reasons.iter().any(|r| r.code == "lexicon"));
            // fp_content makes it promotional; the tier then follows the score.
            let expected = if score >= 7.0 { Action::Ban } else { Action::Review };
            assert_eq!(decide(&analysis, tenure, false), expected);
        }
    }

    #[test]
    fn provisional_content_fingerprint_allows_a_repeat_mute_when_the_reason_is_the_destination() {
        let prepared = prepare(&format!("{AD_BODY}\n@example_seller_bot"));
        let registry = RegistrySnapshot {
            provisional_destinations: ["example_seller_bot".into()].into(),
            fingerprints: fingerprints(&prepare(AD_BODY), false),
            ..RegistrySnapshot::default()
        };
        let analysis = spam::analyze(
            &prepared,
            None,
            &registry,
            &Context {
                tenure: Tenure::New,
                edit_age_secs: None,
                account_scan_hit: false,
            },
        );
        assert_eq!(
            (analysis.score, analysis.campaign),
            (5.0, CampaignEvidence::Provisional)
        );
        assert!(analysis.fp_content);
        assert!(analysis.reasons.iter().any(|r| r.code == "provisional_dest"));
        assert!(
            !analysis
                .reasons
                .iter()
                .any(|r| r.code == "fp_provisional" || r.code == "lexicon")
        );
        assert_eq!(decide(&analysis, Tenure::New, true), Action::DeleteMute(600));
        assert_eq!(decide(&analysis, Tenure::New, false), Action::Review);
    }

    #[test]
    fn lexicon_allows_a_repeat_mute_without_campaign_evidence() {
        let analysis = spam::analyze(
            &prepare("出售官key @example_seller_bot"),
            None,
            &RegistrySnapshot::default(),
            &Context {
                tenure: Tenure::New,
                edit_age_secs: None,
                account_scan_hit: false,
            },
        );
        assert!((4.0..7.0).contains(&analysis.score));
        assert_eq!(analysis.campaign, CampaignEvidence::None);
        assert!(analysis.reasons.iter().any(|r| r.code == "lexicon"));
        assert_eq!(decide(&analysis, Tenure::New, true), Action::DeleteMute(600));
        assert_eq!(decide(&analysis, Tenure::New, false), Action::Review);
    }

    #[test]
    fn judge_assist_does_not_promote_a_bare_destination_mention_to_mute() {
        let settings = Settings::from_pairs([
            ("BOT_TOKEN", "test-token"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("CAP_ADMIN_KEY", "test-key"),
            ("LLM_MODE", "assist"),
        ])
        .unwrap();
        let mut analysis = spam::analyze(
            &prepare("@example_seller_bot"),
            None,
            &RegistrySnapshot {
                provisional_destinations: ["example_seller_bot".into()].into(),
                ..RegistrySnapshot::default()
            },
            &Context {
                tenure: Tenure::New,
                edit_age_secs: None,
                account_scan_hit: false,
            },
        );
        let action = decide(&analysis, Tenure::New, false);
        assert_eq!(action, Action::Review);
        let outcome = JudgeOutcome::Verdict {
            provider: "openai".into(),
            p_spam: 0.99,
        };
        assert_eq!(
            apply_judgment(action, &mut analysis, &settings, outcome),
            Action::Review
        );
    }

    #[test]
    fn judge_refusal_preserves_enforcement_and_shadow_tiers() {
        let mut settings = Settings::from_pairs([
            ("BOT_TOKEN", "test-token"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("CAP_ADMIN_KEY", "test-key"),
        ])
        .unwrap();
        for (mode, original, expected) in [
            (LlmMode::Assist, Action::None, Action::Review),
            (LlmMode::Assist, Action::Review, Action::Review),
            (LlmMode::Shadow, Action::None, Action::None),
            (LlmMode::Shadow, Action::Review, Action::Review),
            (LlmMode::Shadow, Action::Ban, Action::Ban),
            (LlmMode::Assist, Action::Ban, Action::Ban),
            (LlmMode::Shadow, Action::DeleteMute(86_400), Action::DeleteMute(86_400)),
            (LlmMode::Assist, Action::DeleteMute(600), Action::DeleteMute(600)),
        ] {
            let mut analysis = Analysis {
                lexicon: 0.0,
                categories: Vec::new(),
                score: 0.0,
                reasons: Vec::new(),
                campaign: CampaignEvidence::None,
                warning_context: false,
                fp_hits: Vec::new(),
                fp_content: false,
                fp_confirmed_body: None,
                dest_hits: Vec::new(),
            };
            let outcome = JudgeOutcome::Refused {
                provider: "fixture".into(),
            };
            settings.llm_mode = mode;
            assert_eq!(apply_judgment(original, &mut analysis, &settings, outcome), expected);
            assert_eq!(analysis.reasons[0].code, "judge_refused");
        }
    }
}
