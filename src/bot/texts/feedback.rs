//! Plain-text reports contain only aggregate counts and fixed signal labels.

use std::fmt::Write;

use crate::db::{feedback_messages, learned_names};
use crate::feedback::{Rule, Signal, Summary};

pub(in crate::bot) const NO_SOURCE: &str = "目前沒有可查閱的來源群。";
pub(in crate::bot) const UNAVAILABLE: &str = "暫時無法讀取自學回饋，請稍後再試。";
pub(in crate::bot) const USAGE: &str =
    "請用 /learned feedback [頁碼]，頁碼從 1 開始。輸入 /learned feedback 查看第一頁。";

pub(in crate::bot) fn append_hint(text: &mut String) {
    const HINT: &str = "\n\n逐群查看自學回饋：/learned feedback";
    if text.encode_utf16().count() + HINT.encode_utf16().count() <= 4096 {
        text.push_str(HINT);
    }
}

fn label(signal: Signal) -> &'static str {
    match signal {
        Signal::Premium => "Premium",
        Signal::Latin => "拉丁字母姓名",
        Signal::Styled => "特殊字體姓名",
        Signal::NoUsername => "無使用者名稱",
        Signal::NoAvatar => "無頭貼",
        Signal::HasBio => "有簡介",
        Signal::HasChannel => "有個人頻道",
        Signal::BioDestination => "簡介含連結或帳號",
        Signal::BioAd => "簡介含廣告詞",
        Signal::ChannelDestination => "頻道含連結或帳號",
        Signal::SharedAvatar => "共用頭貼",
        Signal::NameEmoji => "姓名含表情符號",
        Signal::Status => "命中已知狀態規則",
        Signal::PromoName => "姓名含廣告詞組",
    }
}

pub(super) fn rule_line(rule: Rule) -> String {
    let [first, second] = rule.pair;
    format!(
        "{}＋{}（權重 {:+}，移除命中 {} 人、對照命中 0/{} 人）",
        label(first),
        label(second),
        rule.points,
        rule.removed,
        rule.controls
    )
}

pub(in crate::bot) fn report(
    chat: i64,
    (page, pages): (usize, usize),
    profile: &Summary,
    messages: &feedback_messages::Summary,
    names: &learned_names::Counts,
    name_gate: bool,
    paused: bool,
) -> String {
    let state = if paused {
        "已暫停送審及姓名自動封鎖，以下為歷史資料回算結果。"
    } else if name_gate {
        "姓名規律達標後會在直接入群時自動封鎖。個人檔案組合與訊息規則僅送審。"
    } else {
        "姓名自動封鎖未啟用。個人檔案組合與訊息規則僅送審。"
    };
    let mut text = format!(
        "📊 近 30 天自學回饋（第 {page}／{pages} 頁）\n群組 {chat}\n{state}\n\
         有效移除 {} 人、人工放行 {} 人、正常對照 {} 人\n\
         群內訊息規則 {} 條\nGemini 正樣本 {} 則、負樣本 {} 則（每人最多一則）\n\
         撤回判定後會重新計算。\n\n\
         姓名學習可用的人工拒絕 {} 人，已自動封鎖 {} 人\n\
         姓名對照 {}/20 人（可信 {}/5）\n\
         其中檔案完整 {}/10 人（可信 {} 人，結構比對用）\n\
         片段須至少 5 人跨 2 天遭拒，結構須 10 人跨 3 天，皆須無對照命中。",
        profile.removed,
        profile.released,
        profile.regular,
        messages.rules,
        messages.gemini_positive,
        messages.gemini_negative,
        names.removed,
        names.blocked,
        names.controls,
        names.trusted,
        names.complete,
        names.complete_trusted,
    );
    if page > 1 {
        let _ = write!(text, "\n上一頁 /learned feedback {}", page - 1);
    }
    if page < pages {
        let _ = write!(text, "\n下一頁 /learned feedback {}", page + 1);
    }
    text.push_str("\n\n個人檔案特徵權重");
    if profile.weights.is_empty() {
        text.push_str("\n目前沒有可區分的特徵。");
    } else {
        text.push_str("（正值較常見於移除組，負值較常見於對照組）");
        for &(signal, points) in &profile.weights {
            let _ = write!(text, "\n{} {points:+}", label(signal));
        }
    }
    let _ = write!(text, "\n\n自動組合審核規則 {} 條", profile.rules.len());
    let mut remaining = 4096usize.saturating_sub(text.encode_utf16().count());
    for (index, &rule) in profile.rules.iter().enumerate() {
        let line = format!("\n• {}", rule_line(rule));
        let units = line.encode_utf16().count();
        if units + 32 > remaining {
            let _ = write!(text, "\n另有 {} 條未列出。", profile.rules.len() - index);
            break;
        }
        text.push_str(&line);
        remaining -= units;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule() -> Rule {
        Rule {
            pair: [Signal::BioDestination, Signal::NoAvatar],
            removed: 7,
            controls: 36,
            points: 75,
        }
    }

    #[test]
    fn report_keeps_counts_weights_corrections_and_navigation_together() {
        let profile = Summary {
            removed: 9,
            released: 8,
            regular: 32,
            rules: vec![rule()],
            weights: vec![(Signal::BioAd, 24), (Signal::NameEmoji, -33)],
        };
        let messages = feedback_messages::Summary {
            rules: 3,
            gemini_positive: 11,
            gemini_negative: 6,
        };
        let names = learned_names::Counts {
            removed: 7,
            controls: 29,
            trusted: 8,
            complete: 19,
            complete_trusted: 5,
            blocked: 2,
        };
        let text = report(-100111, (2, 3), &profile, &messages, &names, true, false);
        for expected in [
            "近 30 天自學回饋（第 2／3 頁）",
            "姓名規律達標後會在直接入群時自動封鎖",
            "姓名學習可用的人工拒絕 7 人，已自動封鎖 2 人",
            "姓名對照 29/20 人（可信 8/5）",
            "其中檔案完整 19/10 人（可信 5 人，結構比對用）",
            "群組 -100111",
            "有效移除 9 人、人工放行 8 人、正常對照 32 人",
            "群內訊息規則 3 條",
            "Gemini 正樣本 11 則、負樣本 6 則",
            "撤回判定後會重新計算",
            "上一頁 /learned feedback 1",
            "下一頁 /learned feedback 3",
            "簡介含廣告詞 +24",
            "姓名含表情符號 -33",
            "自動組合審核規則 1 條",
            "簡介含連結或帳號＋無頭貼（權重 +75，移除命中 7 人、對照命中 0/36 人）",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        let mut many = profile;
        many.rules = vec![rule(); 150];
        let text = report(-100111, (1, 1), &many, &messages, &names, true, true);
        assert!(text.contains("已暫停送審及姓名自動封鎖"));
        assert!(!text.contains("達標後會在直接入群時自動封鎖"));
        assert!(text.encode_utf16().count() <= 4096);
        assert!(text.ends_with("條未列出。"));
        assert!(!text.contains("/learned feedback"));
    }

    #[test]
    fn hint_never_displaces_an_existing_group() {
        let mut text = "📊".repeat(2047);
        let before = text.clone();
        append_hint(&mut text);
        assert_eq!(text, before);
        let mut short = "已學習的規則".to_owned();
        append_hint(&mut short);
        assert!(short.ends_with("/learned feedback"));
    }

    #[test]
    fn review_reasons_are_specific_and_do_not_promise_automatic_enforcement() {
        use super::super::{CardIdentity, ProfileSignal, feedback_message_reason, profile_review_card};
        let identity = CardIdentity::new(-100111, "Example Group", 42, "Alice");
        let card = profile_review_card(&identity, ProfileSignal::Feedback(rule()), false, 180);
        assert!(card.contains("本群自學組合僅送審"));
        assert!(card.contains(&rule_line(rule())));
        assert!(card.contains("改用一般驗證"));
        assert_eq!(
            super::super::moderation_reason("feedback_review_only"),
            "本群自學訊息比對"
        );
        assert!(feedback_message_reason().contains("重複或相似訊息，僅送審"));
    }
}
