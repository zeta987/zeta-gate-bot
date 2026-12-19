use crate::bot::card_identity::clean_name;
use crate::bot::texts::CardIdentity;
use crate::db::sweep_scoring::{
    SWEEP_BIO_DEST, SWEEP_CHANNEL_DEST, SWEEP_CONFIRMED_DEST, SWEEP_NAME_LATIN, SWEEP_NAME_STYLED,
    SWEEP_REPEAT_REJECTION, SWEEP_SHARED_AVATAR,
};
use crate::db::sweep_state::{SweepAction, SweepBatch, SweepSelection, SweepState, SweepTargetResult};
use crate::tg::types::InlineKeyboardMarkup;

use super::super::commands::callback_button;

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

pub(super) fn render(batch: &SweepBatch, source: &str) -> (String, InlineKeyboardMarkup) {
    let mut text = format!("成員巡查 #{}\n來源群組 {source}\n", batch.id);
    // Older workers reject the extra field instead of treating this as an ordinary sweep.
    let marker = if batch.nominated() { ":n" } else { "" };
    let prefix = format!("sw:{}:{}{marker}", batch.id, batch.version);
    let mut keyboard = Vec::new();
    if let Some((tier, _)) = batch.entries.first().and_then(|entry| entry.candidate.nomination) {
        let priority = if tier == 'A' { "A 優先" } else { "B 待核實" };
        text.push_str(&format!(
            "{priority} · 人工提名，未裁定\n未自動處分。僅限審核群群主操作，卡片有效 15 分鐘。\n"
        ));
    }
    let selected = batch
        .entries
        .iter()
        .filter(|entry| entry.selected && entry.result.is_none())
        .count();
    if batch.state == SweepState::Open {
        text.push_str(&format!(
            "已選 {selected} 位。移出維持 60 秒，封鎖會持續到管理員解除。\n"
        ));
    }
    for (index, entry) in batch.entries.iter().enumerate() {
        let candidate = &entry.candidate;
        let name: String = clean_name(&candidate.name, candidate.user_id)
            .chars()
            .take(36)
            .collect();
        let label = if name.is_empty() {
            CardIdentity::new(batch.source_chat_id, "", candidate.user_id, "").user_plain()
        } else {
            format!("{name}（{}）", candidate.user_id)
        };
        let reasons: Vec<_> = [
            (SWEEP_NAME_LATIN, "拉丁文字名稱"),
            (SWEEP_NAME_STYLED, "特殊字體名稱"),
            (SWEEP_BIO_DEST, "簡介有目的地"),
            (SWEEP_CHANNEL_DEST, "個人頻道有目的地"),
            (SWEEP_CONFIRMED_DEST, "已確認的目的地"),
            (SWEEP_SHARED_AVATAR, "頭像與既有處置紀錄相符"),
            (SWEEP_REPEAT_REJECTION, "同群多次明確驗證拒絕"),
        ]
        .into_iter()
        .filter_map(|(flag, label)| (candidate.reasons & flag != 0).then_some(label))
        .collect();
        let status = match entry.result {
            Some(SweepTargetResult::Succeeded) => "已處置",
            Some(SweepTargetResult::SucceededWithoutRecord) => "已處置，封鎖紀錄未寫入",
            Some(SweepTargetResult::Skipped) => "已略過",
            Some(SweepTargetResult::Failed) => "未完成",
            Some(SweepTargetResult::Uncertain) => "結果待人工確認",
            None if entry.attempted => "結果待人工確認",
            None if matches!(batch.state, SweepState::Claimed(_)) && entry.selected => "尚未處置",
            None if entry.selected => "已勾選",
            None => "待審",
        };
        let number = if let Some((tier, ordinal)) = candidate.nomination {
            let number = format!("{tier}{ordinal}");
            text.push_str(&format!("\n{number}. {label} · {status}"));
            number
        } else {
            let number = (index + 1).to_string();
            text.push_str(&format!(
                "\n{number}. {label} · {} 分 · {}\n{}",
                candidate.score,
                status,
                reasons.join("、")
            ));
            number
        };
        if batch.state == SweepState::Open && entry.result.is_none() {
            let name = if name.is_empty() { &label } else { &name };
            keyboard.push(vec![callback_button(
                format!("{} {number}. {name}", if entry.selected { "☑" } else { "☐" }),
                format!("{prefix}:t{index},{}", u8::from(!entry.selected)),
            )]);
        }
    }
    if batch.state == SweepState::Open {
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
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sweep_state::{SweepCandidate, SweepEntry};

    #[test]
    fn candidate_names_are_single_line_and_defanged_in_text_and_buttons() {
        let mut batch = SweepBatch {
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
                    joined_at: None,
                    generation: 1,
                    score: 1,
                    reasons: SWEEP_NAME_LATIN,
                    nomination: None,
                },
                selected: false,
                attempted: false,
                result: None,
            }],
        };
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
            let (text, keyboard) = render(&batch, "Example Group（-100123）");
            assert!(text.contains(&format!("\n1. {body_name} · 1 分 · 待審\n")));
            assert_eq!(keyboard.inline_keyboard[0][0].text, format!("☐ 1. {button_name}"));
        }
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
