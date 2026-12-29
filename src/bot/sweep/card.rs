use serde_json::{Value, json};

use crate::bot::card_identity::clean_name;
use crate::bot::texts;
use crate::db::sweep_scoring::{
    SWEEP_BIO_DEST, SWEEP_CHANNEL_DEST, SWEEP_CONFIRMED_DEST, SWEEP_NAME_LATIN, SWEEP_NAME_PROMO, SWEEP_NAME_STYLED,
    SWEEP_REPEAT_REJECTION, SWEEP_SHARED_AVATAR,
};
use crate::db::sweep_state::{SweepAction, SweepBatch, SweepSelection, SweepState, SweepTargetResult};
use crate::tg::types::InlineKeyboardMarkup;

use super::super::commands::callback_button;

pub(super) fn reasons(flags: u8) -> impl Iterator<Item = &'static str> {
    [
        (SWEEP_NAME_LATIN, "拉丁文字名稱"),
        (SWEEP_NAME_STYLED, "特殊字體名稱"),
        (SWEEP_NAME_PROMO, "名稱含高風險宣傳詞組"),
        (SWEEP_BIO_DEST, "簡介有目的地"),
        (SWEEP_CHANNEL_DEST, "個人頻道有目的地"),
        (SWEEP_CONFIRMED_DEST, "已確認的目的地"),
        (SWEEP_SHARED_AVATAR, "頭像與既有處置紀錄相符"),
        (SWEEP_REPEAT_REJECTION, "同群多次明確驗證拒絕"),
    ]
    .into_iter()
    .filter_map(move |(flag, label)| (flags & flag != 0).then_some(label))
}

#[derive(Clone, Copy)]
pub(super) enum SweepChoice {
    Select(SweepSelection),
    Apply(SweepAction),
    Skip,
}

pub(super) fn parse(data: &str) -> Option<(i64, i64, bool, SweepChoice)> {
    let mut parts = data.strip_prefix("sw:")?.split(':');
    let id: i64 = parts.next()?.parse().ok()?;
    let version: i64 = parts.next()?.parse().ok()?;
    let action = parts.next()?;
    let nominated = action == "n";
    let action = if nominated { parts.next()? } else { action };
    if id <= 0 || version < 0 || parts.next().is_some() {
        return None;
    }
    let choice = match action {
        "all" => SweepChoice::Select(SweepSelection::All),
        "skip" => SweepChoice::Skip,
        "kick" => SweepChoice::Apply(SweepAction::Kick),
        "ban" => SweepChoice::Apply(SweepAction::Ban),
        _ => {
            let (index, state) = action.strip_prefix("t")?.split_once(',')?;
            let index: usize = index.parse().ok()?;
            let selected = match state {
                "1" => true,
                "0" => false,
                _ => return None,
            };
            SweepChoice::Select(SweepSelection::Set { index, selected })
        }
    };
    Some((id, version, nominated, choice))
}

pub(super) fn render(
    batch: &SweepBatch,
    source: &str,
    group_username: Option<&str>,
    interactive_at: Option<i64>,
) -> (String, InlineKeyboardMarkup, Vec<Value>) {
    let mut text = format!("成員巡查 #{}\n來源群組 {source}\n", batch.id);
    let mut entities: Vec<_> = texts::group_link_entity(&text, batch.source_chat_id, group_username, None)
        .into_iter()
        .collect();
    let live = batch.state == SweepState::Open
        && interactive_at.is_some_and(|now| (batch.created_at..batch.expires_at).contains(&now));
    // Older workers reject the extra field instead of treating this as an ordinary sweep.
    let marker = if batch.nominated() { ":n" } else { "" };
    let prefix = format!("sw:{}:{}{marker}", batch.id, batch.version);
    let mut keyboard = Vec::new();
    let mut example = Vec::new();
    if let Some((tier, _)) = batch.entries.first().and_then(|entry| entry.candidate.nomination) {
        let priority = if tier == 'A' { "A 優先" } else { "B 待核實" };
        if batch.state != SweepState::Open {
            text.push_str(&format!("{priority} · 人工提名，已結案\n"));
        } else if batch
            .entries
            .iter()
            .any(|entry| entry.attempted || entry.result.is_some())
        {
            text.push_str(&format!("{priority} · 人工提名，部分已處理\n僅限審核群群主操作。\n"));
        } else {
            text.push_str(&format!(
                "{priority} · 人工提名，未裁定\n未自動處分。僅限審核群群主操作。\n"
            ));
        }
    }
    let selected = batch
        .entries
        .iter()
        .filter(|entry| entry.selected && !entry.attempted && entry.result.is_none())
        .count();
    if batch.state == SweepState::Open {
        text.push_str(&format!(
            "點姓名可查看檔案，請核對數字 ID。\n已選 {selected} 位。移出維持 60 秒，封鎖會持續到管理員解除。\n"
        ));
    }
    for (index, entry) in batch.entries.iter().enumerate() {
        let candidate = &entry.candidate;
        let name: String = clean_name(&candidate.name, candidate.user_id)
            .chars()
            .take(36)
            .collect();
        let display = if name.is_empty() { "未知成員" } else { &name };
        let number = candidate
            .nomination
            .map_or_else(|| (index + 1).to_string(), |(tier, ordinal)| format!("{tier}{ordinal}"));
        text.push_str(&format!("\n{number}. "));
        if candidate.user_id > 0 {
            // A permanent card must not follow a username that later changes hands.
            entities.push(json!({
                "type":"text_link",
                "offset":text.encode_utf16().count(),
                "length":display.encode_utf16().count(),
                "url":format!("tg://user?id={}", candidate.user_id),
            }));
        }
        let label = format!("{display}（{}）", candidate.user_id);
        text.push_str(&label);
        let reasons: Vec<_> = reasons(candidate.reasons).collect();
        let status = match entry.result {
            Some(SweepTargetResult::Succeeded) => match entry.action {
                Some(SweepAction::Kick) => "已處置（移出 60 秒）",
                Some(SweepAction::Ban) => "已處置（永久封鎖）",
                None => "已處置",
            },
            Some(SweepTargetResult::SucceededWithoutRecord) if entry.action == Some(SweepAction::Ban) => {
                "已處置（永久封鎖），封鎖紀錄未寫入"
            }
            Some(SweepTargetResult::SucceededWithoutRecord) => "已處置，封鎖紀錄未寫入",
            Some(SweepTargetResult::Skipped) => "已略過",
            Some(SweepTargetResult::Failed) => "未完成",
            Some(SweepTargetResult::Uncertain) => "結果待人工確認",
            None if entry.attempted => "結果待人工確認",
            None if batch.state == SweepState::Skipped => "已略過",
            None if matches!(batch.state, SweepState::Claimed(_)) => "未處置（已結案）",
            None if entry.selected => "已勾選",
            None => "待審",
        };
        if candidate.nomination.is_some() {
            text.push_str(&format!(" · {status}"));
        } else {
            text.push_str(&format!(
                " · {} 分 · {}\n{}",
                candidate.score,
                status,
                reasons.join("、")
            ));
            if let Some((_, hint)) = &candidate.avatar_hint {
                // Reserve space for all 12 rows, including astral names and every reason.
                text.push('\n');
                text.push_str(texts::utf16_prefix(hint, 64));
            }
        }
        if live && !entry.attempted && entry.result.is_none() {
            let name = if name.is_empty() { &label } else { &name };
            keyboard.push(vec![callback_button(
                format!("{} {number}. {name}", if entry.selected { "☑" } else { "☐" }),
                format!("{prefix}:t{index},{}", u8::from(!entry.selected)),
            )]);
            if example.len() < 2 && candidate.user_id > 0 {
                example.push(number);
            }
        }
    }
    if live {
        if !example.is_empty() {
            text.push_str(&format!(
                "\n\n僅限發起巡查的審核群群主。回覆此卡 /kick {} 會立即永久封鎖指定成員，無須勾選。",
                example.join(" ")
            ));
        }
        keyboard.push(vec![
            callback_button("全選", format!("{prefix}:all")),
            callback_button("略過", format!("{prefix}:skip")),
        ]);
        if selected > 0 {
            keyboard.push(vec![
                callback_button(format!("移出 {selected} 位"), format!("{prefix}:kick")),
                callback_button(format!("封鎖 {selected} 位"), format!("{prefix}:ban")),
            ]);
        }
    }
    (
        text,
        InlineKeyboardMarkup {
            inline_keyboard: keyboard,
        },
        entities,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sweep_state::{SweepCandidate, SweepEntry};

    fn entity_text<'a>(text: &'a str, entity: &Value) -> &'a str {
        crate::tg::extract::utf16_slice(
            text,
            entity["offset"].as_u64().unwrap() as usize,
            entity["length"].as_u64().unwrap() as usize,
        )
        .unwrap()
    }

    fn batch() -> SweepBatch {
        SweepBatch {
            id: 1,
            source_chat_id: -100123,
            actor_id: 9,
            card_chat_id: -100999,
            card_message_id: None,
            created_at: 1,
            expires_at: 2,
            version: 0,
            state: SweepState::Open,
            entries: vec![SweepEntry {
                candidate: SweepCandidate {
                    user_id: 42,
                    name: String::new(),
                    username: None,
                    joined_at: None,
                    generation: 1,
                    score: 1,
                    reasons: SWEEP_NAME_LATIN,
                    avatar_hint: None,
                    nomination: None,
                },
                selected: false,
                attempted: false,
                action: None,
                result: None,
            }],
        }
    }

    #[test]
    fn candidate_names_are_single_line_and_defanged_in_text_and_buttons() {
        let mut batch = batch();
        for (raw, body_name, button_name) in [
            (
                "Alice\u{2028}\u{202e}@test\u{2066} https://example.org",
                "Alice ＠test https：//example．org（42）",
                "Alice ＠test https：//example．org",
            ),
            (
                "0123456789abcdefghijklmnopqrstuvwxyz-more",
                "0123456789abcdefghijklmnopqrstuvwxyz（42）",
                "0123456789abcdefghijklmnopqrstuvwxyz",
            ),
            ("\u{2067}\u{2028}", "未知成員（42）", "未知成員（42）"),
        ] {
            batch.entries[0].candidate.name = raw.to_owned();
            let (text, keyboard, entities) = render(&batch, "Example Group（-100123）", None, Some(1));
            assert!(text.contains(&format!("\n1. {body_name} · 1 分 · 待審\n")));
            assert_eq!(keyboard.inline_keyboard[0][0].text, format!("☐ 1. {button_name}"));
            assert_eq!(entities[1]["url"], "tg://user?id=42");
            assert_eq!(
                entity_text(&text, &entities[1]),
                body_name.strip_suffix("（42）").unwrap()
            );
        }
    }

    #[test]
    fn full_card_bounds_avatar_hints_and_keeps_numeric_links_and_buttons() {
        let mut batch = batch();
        let mut entry = batch.entries.pop().unwrap();
        entry.candidate.name = "🦉".repeat(36);
        entry.candidate.reasons = u8::MAX;
        entry.candidate.score = u8::MAX;
        entry.candidate.avatar_hint = Some((-20, format!("頭貼 🦉{}", "🦉".repeat(100))));
        for index in 0..crate::db::sweep_state::MAX_SWEEP_CANDIDATES {
            entry.candidate.user_id = i64::MAX - index as i64;
            batch.entries.push(entry.clone());
        }
        let (text, keys, entities) = render(&batch, &"🦉".repeat(64), None, Some(1));
        assert!(text.encode_utf16().count() <= 4096);
        assert_eq!(text.matches("頭貼 🦉").count(), batch.entries.len());
        for (index, entry) in batch.entries.iter().enumerate() {
            let url = format!("tg://user?id={}", entry.candidate.user_id);
            let entity = entities.iter().find(|e| e["url"] == url).unwrap();
            assert_eq!(entity_text(&text, entity), entry.candidate.name);
            assert_eq!(
                json!(keys.inline_keyboard[index][0])["callback_data"],
                format!("sw:1:0:t{index},1")
            );
        }
    }

    #[test]
    fn repeated_names_and_astral_characters_keep_distinct_utf16_spans() {
        let mut batch = batch();
        batch.entries[0].candidate.name = "🦉 Alice".into();
        batch.entries[0].candidate.username = Some("Example_User".into());
        let mut other = batch.entries[0].clone();
        other.candidate.user_id = 43;
        other.candidate.username = Some("invalid?start=example".into());
        batch.entries.push(other);
        let source = "🦉 Alice（-100123）";
        let (text, keyboard, entities) = render(&batch, source, Some("example_group"), Some(1));
        assert_eq!(entities.len(), 3);
        assert_eq!(entities[0]["url"], "https://t.me/example_group");
        assert_eq!(entities[1]["url"], "tg://user?id=42");
        assert_eq!(entities[2]["url"], "tg://user?id=43");
        assert!(text.contains("回覆此卡 /kick 1 2 會立即永久封鎖"));
        assert_eq!(json!(keyboard.inline_keyboard[0][0])["callback_data"], "sw:1:0:t0,1");
        for (index, entity) in entities.iter().enumerate() {
            assert_eq!(entity["type"], "text_link");
            assert_eq!(entity_text(&text, entity), "🦉 Alice");
            if index > 0 {
                assert!(entity["offset"].as_u64() > entities[index - 1]["offset"].as_u64());
            }
        }
        let (expired_body, keys, expired) = render(&batch, source, None, Some(batch.expires_at));
        assert!(!expired_body.contains("/kick"));
        assert!(keys.inline_keyboard.is_empty());
        assert_eq!(expired[1]["url"], "tg://user?id=42");
        batch.state = SweepState::Skipped;
        let (closed_body, _, closed) = render(&batch, source, None, Some(1));
        assert!(!closed_body.contains("/kick"));
        assert_eq!(closed[1]["url"], "tg://user?id=42");
    }

    #[test]
    fn permanent_cards_keep_controls_but_drop_stale_names_and_attempted_buttons() {
        let mut batch = batch();
        batch.expires_at = i64::MAX;
        batch.entries[0].candidate.username = Some("Example_User".into());
        let mut frozen = batch.entries[0].clone();
        frozen.attempted = true;
        frozen.candidate.user_id = 43;
        batch.entries.push(frozen);
        let (text, keyboard, entities) =
            render(&batch, "Example Group（-100123）", None, Some(batch.created_at + 86400));
        assert!(text.contains("/kick 1 會立即永久封鎖"));
        assert_eq!(entities[1]["url"], "tg://user?id=42");
        assert_eq!(entities[2]["url"], "tg://user?id=43");
        let markup = json!(keyboard).to_string();
        assert!(markup.contains(":t0,1") && markup.contains(":skip"));
        assert!(!markup.contains(":t1,1"));
    }

    #[test]
    fn reply_hint_tracks_only_remaining_labels_on_the_original_card() {
        let mut batch = batch();
        let template = batch.entries.pop().unwrap();
        for ordinal in [1, 2, 3, 8] {
            let mut entry = template.clone();
            entry.candidate.user_id += i64::from(ordinal);
            entry.candidate.nomination = Some(('A', ordinal));
            batch.entries.push(entry);
        }
        batch.entries[1].attempted = true;
        batch.entries[3].result = Some(SweepTargetResult::Skipped);
        let source = "Example Group（-100123）";
        let (body, _, _) = render(&batch, source, None, Some(1));
        assert!(body.contains("僅限發起巡查的審核群群主。回覆此卡 /kick A1 A3 會立即永久封鎖"));
        let (status, _, _) = render(&batch, source, None, None);
        assert!(!status.contains("/kick"));
        batch.entries[0].result = Some(SweepTargetResult::Succeeded);
        assert!(
            render(&batch, source, None, Some(1))
                .0
                .contains("/kick A3 會立即永久封鎖")
        );
        batch.entries[2].attempted = true;
        assert!(!render(&batch, source, None, Some(1)).0.contains("/kick"));
    }

    #[test]
    fn mixed_actions_and_legacy_successes_keep_their_own_labels() {
        let mut batch = batch();
        let mut entry = batch.entries.pop().unwrap();
        entry.result = Some(SweepTargetResult::Succeeded);
        entry.attempted = true;
        for action in [Some(SweepAction::Kick), Some(SweepAction::Ban), None] {
            entry.action = action;
            batch.entries.push(entry.clone());
        }
        let (text, _, _) = render(&batch, "Example Group（-100123）", None, None);
        let statuses: Vec<_> = text
            .lines()
            .filter_map(|line| line.split_once("分 · ").map(|(_, s)| s))
            .collect();
        assert_eq!(statuses, ["已處置（移出 60 秒）", "已處置（永久封鎖）", "已處置"]);
    }

    #[test]
    fn closed_cards_do_not_present_unprocessed_rows_as_pending() {
        let mut batch = batch();
        batch.entries[0].candidate.nomination = Some(('A', 2));
        for state in [SweepState::Skipped, SweepState::Claimed(SweepAction::Ban)] {
            batch.state = state;
            let (body, markup, _) = render(&batch, "Example Group（-100123）", None, Some(1));
            assert!(body.contains("已結案"));
            assert!(!body.contains("未裁定") && !body.contains("待審") && !body.contains("/kick"));
            assert!(markup.inline_keyboard.is_empty());
        }
    }

    #[test]
    fn invalid_ids_never_become_links_or_command_examples() {
        let mut batch = batch();
        batch.entries[0].candidate.user_id = -42;
        batch.entries[0].candidate.username = Some("example_user".into());
        let (text, _, entities) = render(&batch, "Example Group（-100123）", None, Some(1));
        assert_eq!(entities.len(), 1);
        assert!(!text.contains("/kick"));
    }

    #[test]
    fn callback_rejects_invalid_action_and_version() {
        assert!(matches!(
            parse("sw:12:1:t2,0"),
            Some((
                12,
                1,
                false,
                SweepChoice::Select(SweepSelection::Set {
                    index: 2,
                    selected: false
                })
            ))
        ));
        assert!(matches!(
            parse("sw:12:1:n:ban"),
            Some((12, 1, true, SweepChoice::Apply(SweepAction::Ban)))
        ));
        for data in [
            "sw:0:0:ban",
            "sw:12:-1:ban",
            "sw:12:0:ban:skip",
            "sw:12:0:t2,2",
            "sw:12:0:n",
            "sw:12:0:n:n:ban",
        ] {
            assert!(parse(data).is_none(), "{data}");
        }
    }
}
