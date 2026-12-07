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

pub(super) fn parse(data: &str) -> Option<(i64, i64, SweepChoice)> {
    let mut parts = data.strip_prefix("sw:")?.split(':');
    let id: i64 = parts.next()?.parse().ok()?;
    let version: i64 = parts.next()?.parse().ok()?;
    let action = parts.next()?;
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
    Some((id, version, choice))
}

pub(super) fn render(batch: &SweepBatch) -> (String, InlineKeyboardMarkup) {
    let mut text = format!("成員巡查 #{}\n來源群組 {}\n", batch.id, batch.source_chat_id);
    let prefix = format!("sw:{}:{}", batch.id, batch.version);
    let mut keyboard = Vec::new();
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
        let name: String = candidate
            .name
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            .take(36)
            .collect();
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
        text.push_str(&format!(
            "\n{}. {}（{}） · {} 分 · {}\n{}",
            index + 1,
            name,
            candidate.user_id,
            candidate.score,
            status,
            reasons.join("、")
        ));
        if batch.state == SweepState::Open && entry.result.is_none() {
            keyboard.push(vec![callback_button(
                format!("{} {}. {}", if entry.selected { "☑" } else { "☐" }, index + 1, name),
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

    #[test]
    fn callback_rejects_invalid_action_and_version() {
        assert!(matches!(
            parse("sw:12:1:t2,0"),
            Some((
                12,
                1,
                SweepChoice::Select(SweepSelection::Set {
                    index: 2,
                    selected: false
                })
            ))
        ));
        for data in ["sw:0:0:ban", "sw:12:-1:ban", "sw:12:0:ban:skip", "sw:12:0:t2,2"] {
            assert!(parse(data).is_none(), "{data}");
        }
    }
}
