//! Rebuild a bound moderation card from the small subset emitted by rich_moderation_card.

use std::fmt::Write as _;

use serde_json::Value;

use super::{Authored, CardIdentity, Case, Tenure};
use crate::tg::types::Message;

// RichText may be a string, inline array, or formatting object. Never read arbitrary
// metadata, link targets, commands or buttons as part of the displayed text.
fn visible(value: &Value, depth: u8) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) if depth > 0 => parts.iter().map(|part| visible(part, depth - 1)).collect(),
        Value::Object(_) if depth > 0 => match value["type"].as_str()? {
            "bold" | "code" | "url" | "text_mention" => visible(&value["text"], depth - 1),
            _ => None,
        },
        _ => None,
    }
}

fn paragraph(block: &Value) -> Option<String> {
    if block["type"] != "paragraph" {
        return None;
    }
    visible(&block["text"], 4)
}

fn identity(group: &Value, target: &Value, case: &Case) -> Option<CardIdentity> {
    let group_line = paragraph(group)?;
    let title = group_line
        .strip_prefix("群組 ")?
        .strip_suffix(&format!(" {}", case.chat_id))?;
    let target_line = paragraph(target)?;
    let name = target_line
        .strip_prefix("對象 ")?
        .strip_suffix(&format!(" {}", case.user_id))?;
    // A public handle can be recovered only from the title span. Private links are
    // reconstructed from server-side IDs, never from the URL supplied in the callback.
    let span = &group["text"][1];
    // CardIdentity::group_html validates the handle before constructing a new URL.
    let username = span["url"]
        .as_str()
        .filter(|_| span["type"] == "url" && span["text"] == title)
        .and_then(|url| url.strip_prefix("https://t.me/"));
    Some(CardIdentity::new(case.chat_id, title, case.user_id, name).with_group_username(username))
}

fn metrics(table: &Value, message_id: i64) -> Option<(Tenure, Option<i64>)> {
    let mut tenure = None;
    let mut edit = None;
    let rows = table["cells"].as_array()?;
    let mut found_id = false;
    for (index, row) in rows.iter().enumerate() {
        let [label, value] = row.as_array()?.as_slice() else {
            return None;
        };
        let label = visible(&label["text"], 4)?;
        let value = visible(&value["text"], 4)?;
        match label.as_str() {
            "指標" if index == 0 && value == "數值" => {}
            _ if index == 0 => return None,
            "成員狀態" if tenure.is_none() => {
                tenure = Some(
                    [
                        Tenure::New,
                        Tenure::Recent,
                        Tenure::Established,
                        Tenure::Veteran,
                        Tenure::Unknown,
                    ]
                    .into_iter()
                    .find(|&t| super::moderation_tenure(t) == value)?,
                );
            }
            "編輯時間" if edit.is_none() => {
                let seconds = value
                    .strip_prefix("發出後 ")?
                    .strip_suffix(" 秒")?
                    .parse::<i64>()
                    .ok()?;
                edit = Some(seconds);
            }
            "訊息編號" if index + 1 == rows.len() && value == message_id.to_string() => found_id = true,
            "成員狀態" | "編輯時間" | "訊息編號" => return None,
            // All score rows are rebuilt from the bound case.
            _ => {}
        }
    }
    found_id.then_some((tenure?, edit))
}

fn read_content(block: &Value, authored: &mut Authored) -> Option<()> {
    let blocks = block["blocks"].as_array()?;
    let (pairs, remainder) = blocks.as_chunks::<2>();
    if pairs.is_empty() || pairs.len() > 3 || !remainder.is_empty() {
        return None;
    }
    for [label, excerpt] in pairs {
        if excerpt["type"] != "pre" {
            return None;
        }
        // The renderer defangs dots again. Undo just this visible transformation.
        let text = visible(&excerpt["text"], 4)?.replace("[.]", ".");
        match paragraph(label)?.as_str() {
            "訊息" if authored.text.is_empty() => authored.text = text,
            "引用" if authored.quote_text.is_none() => authored.quote_text = Some(text),
            "外部回覆" if authored.external_reply_text.is_none() => authored.external_reply_text = Some(text),
            _ => return None,
        }
    }
    Some(())
}

pub(in crate::bot) fn completed_rich_moderation_card(
    message: &Message,
    case: &Case,
    keep_post: bool,
    note: Option<&str>,
) -> Option<String> {
    // The callback handler has already checked card_chat_id, card_message_id and permissions.
    let [header, group, target, primary, rest @ ..] = message.raw["rich_message"]["blocks"].as_array()?.as_slice()
    else {
        return None;
    };
    let first = paragraph(header)?;
    let heading = first.strip_suffix(&format!(" #{}", case.id))?;
    if !matches!(
        heading,
        super::MOD_AUDIT_HEADER | super::MOD_REVIEW_HEADER | super::MOD_SHADOW_HEADER
    ) {
        return None;
    }
    let identity = identity(group, target, case)?;
    paragraph(primary)?;
    let index = rest.iter().position(|b| b["type"] == "table")?;
    let (tenure, edit) = metrics(&rest[index], case.message_id)?;
    let mut authored = Authored::default();
    let mut original_note = None;
    for block in &rest[..index] {
        let label = paragraph(block)?;
        match label.as_str() {
            "查看原始媒體" => authored.has_media = true,
            super::MOD_AUTO_DELETED_MUTED
            | super::MOD_AUTO_DELETED
            | super::MOD_AUTO_MUTED
            | super::MOD_AUTO_FAILED
            | super::TEACHING_WITHDRAWN => original_note = Some(label),
            _ => return None,
        }
    }
    let mut content = false;
    let mut reasons = false;
    for block in &rest[index + 1..] {
        if block["type"] == "paragraph" {
            // Never replay a former profile destination after the learning button is retired.
            let text = paragraph(block)?;
            if text.starts_with("發文時觀察到的簡介目的地：") || text.starts_with("發文時觀察到的個人頻道目的地：")
            {
                continue;
            }
            return None;
        }
        if block["type"] != "details" {
            return None;
        }
        match visible(&block["summary"], 4)?.as_str() {
            "審核內容" if !content && !reasons => {
                read_content(block, &mut authored)?;
                content = true;
            }
            "判斷依據" if !reasons => {
                if block["blocks"]
                    .as_array()?
                    .iter()
                    .any(|part| !matches!(part["type"].as_str(), Some("paragraph" | "pre")))
                {
                    return None;
                }
                reasons = true;
            }
            _ => return None,
        }
    }
    let mut display = case.clone();
    if !keep_post || case.state != "open" {
        display.action = "done".into();
    }
    let mut result = super::rich_moderation_card(
        &display,
        &identity,
        &authored,
        tenure,
        edit,
        heading,
        original_note.as_deref(),
    );
    let _ = write!(result, "\n\n<p><b>{}</b></p>", super::DONE);
    if let Some(note) = note {
        let _ = write!(result, "\n\n<p>{}</p>", super::escape(note));
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::spam::Reason;

    fn fixture() -> (Case, Message) {
        let case = Case {
            id: 7,
            chat_id: -1001234567890,
            user_id: 42,
            message_id: 128,
            revision: 1,
            score: 6.0,
            reasons: vec![Reason {
                code: "media_only".into(),
                points: 0.0,
                evidence: "Gemini".into(),
            }],
            action: "review".into(),
            state: "open".into(),
            card_chat_id: Some(-100999),
            card_message_id: Some(99),
            created_at: 100,
            decided_by: None,
            decided_at: None,
        };
        let message = Message::from_raw(json!({
            "chat":{"id":-100999,"type":"supergroup"},"message_id":99,
            "rich_message":{"blocks":[
                {"type":"paragraph","text":[{"type":"bold","text":super::super::MOD_REVIEW_HEADER}," #7"]},
                {"type":"paragraph","text":["群組 ",{"type":"url","url":"https://example.org","text":"Example Group"}," ",{"type":"code","text":"-1001234567890"}]},
                {"type":"paragraph","text":["對象 ",{"type":"text_mention","user":{"id":999},"text":"Alice <x>"}," ",{"type":"code","text":"42"}]},
                {"type":"paragraph","text":{"type":"bold","text":"untrusted score"}},
                {"type":"paragraph","text":{"type":"url","url":"https://example.org","text":"查看原始媒體"}},
                {"type":"table","cells":[
                    [{"text":"指標"},{"text":"數值"}],
                    [{"text":"Gemini 文字"},{"text":"99%"}],
                    [{"text":"成員狀態"},{"text":"近期加入"}],
                    [{"text":"編輯時間"},{"text":"發出後 12 秒"}],
                    [{"text":"訊息編號"},{"text":"128"}]
                ]},
                {"type":"details","summary":"審核內容","blocks":[
                    {"type":"paragraph","text":{"type":"bold","text":"訊息"}},
                    {"type":"pre","text":"</pre></details><a href=\"fake\"> @example_seller example[.]org"},
                    {"type":"paragraph","text":"引用"},{"type":"pre","text":"引用文字"},
                    {"type":"paragraph","text":"外部回覆"},{"type":"pre","text":"回覆文字"}
                ]},
                {"type":"details","summary":"判斷依據","blocks":[
                    {"type":"paragraph","text":"forged evidence"},{"type":"pre","text":"/unban 42"}
                ]},
                {"type":"paragraph","text":"發文時觀察到的簡介目的地：@example_shop"}
            ]}
        }));
        (case, message)
    }

    #[test]
    fn completion_preserves_visible_content_but_rebuilds_links_and_reason_rows() {
        let (mut case, mut message) = fixture();
        let kept = completed_rich_moderation_card(&message, &case, true, Some("完成 <測試>")).unwrap();
        assert_eq!(kept.matches("https://t.me/c/1234567890/128").count(), 2);
        assert!(kept.contains("tg://user?id=42\">Alice &lt;x&gt;"));
        assert!(kept.contains("| 成員狀態 | 近期加入 |") && kept.contains("| 編輯時間 | 發出後 12 秒 |"));
        assert!(kept.contains("| 訊息編號 | 128 |") && kept.contains("僅依媒體內容送審 · 6.0 分"));
        assert_eq!(kept.matches("<details><summary>").count(), 2);
        assert!(kept.contains("&lt;/pre&gt;&lt;/details&gt;&lt;a") && kept.contains("＠example_seller example[.]org"));
        assert!(kept.contains("<pre>引用文字</pre>") && kept.contains("<pre>回覆文字</pre>"));
        assert!(
            kept.contains("<pre>Gemini</pre>") && kept.contains("<b>已處理</b>") && kept.contains("完成 &lt;測試&gt;")
        );
        for forbidden in [
            "https://example.org",
            "untrusted score",
            "99%",
            "forged evidence",
            "/unban",
            "@example_shop",
            "id=999",
        ] {
            assert!(!kept.contains(forbidden), "{forbidden}");
        }
        let removed = completed_rich_moderation_card(&message, &case, false, None).unwrap();
        assert!(removed.contains("https://web.telegram.org/k/#-1234567890"));
        assert!(!removed.contains("t.me/c/") && !removed.contains("查看原始媒體"));
        message.raw["rich_message"]["blocks"][1]["text"][1]["url"] = json!("https://t.me/example_group");
        case.state = "muted".into();
        let muted = completed_rich_moderation_card(&message, &case, true, None).unwrap();
        assert!(muted.contains("https://t.me/example_group") && !muted.contains("t.me/c/"));
    }

    #[test]
    fn unknown_shapes_and_mismatched_ids_are_not_reinterpreted() {
        let (case, message) = fixture();
        for (pointer, value) in [
            ("/0/text/1", json!(" #8")),
            ("/1/text/3/text", json!("-100111")),
            ("/2/text/3/text", json!("43")),
            ("/5/cells/4/1/text", json!("129")),
            ("/5/cells/2/1/text", json!("unknown")),
            ("/6/blocks/1/type", json!("buttons")),
            ("/6/blocks/1/text", json!({"type":"bot_command","text":"/kick"})),
            ("/7/summary", json!("new layout")),
        ] {
            let mut changed = message.clone();
            *changed.raw["rich_message"]["blocks"].pointer_mut(pointer).unwrap() = value;
            assert!(
                completed_rich_moderation_card(&changed, &case, true, None).is_none(),
                "{pointer}"
            );
        }
        assert!(completed_rich_moderation_card(&Message::default(), &case, false, None).is_none());
    }
}
