use std::sync::LazyLock;

use regex::Regex;

const MAX_UTTERANCE_CHARS: usize = 48;

static INVITATION: LazyLock<Regex> = LazyLock::new(|| {
    let arrows = r"[⬅←⇐⟸](?:\s*[⬅←⇐⟸])+";
    let gap = r"[\s,:、]*";
    let cue = r"(?:看这(?:里|边|儿)?|本号不私信|主页进群|竹叶进[群裙]|看(?:我的?)?简介|看我的?主页)";
    let invitation = format!(r"{cue}(?:{gap}{cue})?(?:{gap}欢迎(?:咨询(?:合作)?|进群|加入))?");
    Regex::new(&format!(
        r"\A(?:{arrows}{gap}{invitation}|{invitation}{gap}{arrows})[!。.]?\z"
    ))
    .unwrap()
});

/// Recognizes a short, standalone profile invitation in normalized authored text.
/// Matching the full utterance excludes quotes and prose containing an invitation as an example.
pub(crate) fn matches_profile_pointer_invitation(normalized_authored_text: &str) -> bool {
    let utterance = normalized_authored_text.trim();
    utterance.chars().take(MAX_UTTERANCE_CHARS + 1).count() <= MAX_UTTERANCE_CHARS && INVITATION.is_match(utterance)
}

#[cfg(test)]
mod tests {
    use super::matches_profile_pointer_invitation;
    use crate::spam::normalization::normalize;

    #[test]
    fn matches_standalone_invitations_after_standard_normalization() {
        for text in [
            "⬅️⬅️看这",
            "⬅️⬅️本号不私信",
            "⬅️⬅️⬅️本號不私信",
            "⬅️⬅️竹叶进裙，欢迎咨询合作！",
            "← ←\n主頁進群！",
            "看簡介：⬅️⬅️",
            "⬅️⬅️ 本號不私信，主頁進群",
            "⬅️⬅️竹葉進裙，歡迎諮詢合作！",
        ] {
            assert!(matches_profile_pointer_invitation(&normalize(text)), "{text:?}");
        }
    }

    #[test]
    fn excludes_other_pointers_quotes_and_prose() {
        for text in [
            "⬅️看簡介",
            "⬅️➡️看簡介",
            "⬆️⬆️看簡介",
            "⬅️⬅️",
            "看簡介",
            "⬅️⬅️看這張圖",
            "⬅️⬅️看這個網址",
            "⬅️⬅️看這？",
            "⬅️⬅️不要看簡介",
            "別點 ⬅️⬅️看這",
            "⬅️⬅️本號不私信，謹防詐騙",
            "有人發了⬅️⬅️看這，請檢舉",
            "⬅️⬅️『看簡介』",
            "「⬅️⬅️看這」",
            "＞⬅️⬅️看這",
            "⬅️⬅️\n操作說明\n看簡介",
            "介面教學中，若需要查閱使用者資料，可以使用左側圖示。⬅️⬅️看簡介",
        ] {
            assert!(!matches_profile_pointer_invitation(&normalize(text)), "{text:?}");
        }
    }
}
