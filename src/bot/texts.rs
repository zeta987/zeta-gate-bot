//! User-facing strings from the Python bot. Telegram messages use HTML.

use std::fmt::Write as _;

use crate::db::moderation::Case;
use crate::db::name_history::NameMatch;
use crate::locale::Locale;
use crate::model::Authored;
use crate::spam::Tenure;
use crate::teaching::{Format, Original, Signature};

pub(crate) use super::card_identity::CardIdentity;
use super::card_identity::{clean_name, group_url};

mod catalog;
pub(crate) mod commands;
mod duration;
mod en;
pub(in crate::bot) mod feedback;
mod ja;
mod plain_help;
mod rich_completion;
mod ru;
mod zh_cn;
mod zh_tw;

use catalog::render;
pub use catalog::{GroupCatalog, group};
pub use duration::{duration_in, minutes_in};
use duration::{plural_i64, plural_u64};
pub(super) use plain_help::plain_help;
pub(super) use rich_completion::completed_rich_moderation_card;

pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        escaped.push_str(match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            '\'' => "&#x27;",
            _ => {
                escaped.push(ch);
                continue;
            }
        });
    }
    escaped
}

pub fn mention(user_id: i64, name: &str) -> String {
    let label = if name.is_empty() {
        user_id.to_string()
    } else {
        escape(name)
    };
    format!("<a href=\"tg://user?id={user_id}\">{label}</a>")
}

fn display_title(title: &str) -> &str {
    if title.is_empty() { "未知群組" } else { title }
}

pub(super) fn card_chat_plain(chat_id: i64, title: &str) -> String {
    format!("{}（{chat_id}）", display_title(&clean_name(title, chat_id)))
}

/// Only link the title line of a bound review card. Body excerpts are untrusted.
pub(super) fn group_link_entity(
    body: &str,
    chat_id: i64,
    username: Option<&str>,
    message_id: Option<i64>,
) -> Option<serde_json::Value> {
    let (header, body) = body.split_once('\n')?;
    let line = body.lines().next()?;
    let prefix = ["群組 ", "來源群組 "]
        .into_iter()
        .find(|prefix| line.starts_with(prefix))?;
    let title = line.strip_prefix(prefix)?.strip_suffix(&format!("（{chat_id}）"))?;
    if title.trim().is_empty() {
        return None;
    }
    let url = group_url(chat_id, username, message_id)?;
    Some(serde_json::json!({
        "type": "text_link",
        "url": url,
        "offset": header.encode_utf16().count() + 1 + prefix.encode_utf16().count(),
        "length": title.encode_utf16().count(),
    }))
}

impl CardIdentity {
    fn display_name(&self) -> &str {
        if !self.name.is_empty() {
            &self.name
        } else if self.user_id < 0 {
            "未知頻道"
        } else {
            "未知成員"
        }
    }

    pub(super) fn chat_plain(&self) -> String {
        format!("{}（{}）", display_title(&self.title), self.chat_id)
    }

    pub(super) fn user_plain(&self) -> String {
        format!("{}（{}）", self.display_name(), self.user_id)
    }

    fn user_html(&self) -> String {
        let user = if self.user_id > 0 {
            mention(self.user_id, self.display_name())
        } else {
            escape(self.display_name())
        };
        format!("{user} <code>{}</code>", self.user_id)
    }

    fn group_html(&self, post: Option<i64>) -> String {
        let title = escape(display_title(&self.title));
        let label = match group_url(self.chat_id, self.group_username.as_deref(), post) {
            Some(url) => format!("<a href=\"{url}\">{title}</a>"),
            None => title,
        };
        format!("{label} <code>{}</code>", self.chat_id)
    }

    fn html(&self) -> String {
        self.html_at(None)
    }

    fn html_at(&self, post: Option<i64>) -> String {
        format!("群組 {}\n對象 {}", self.group_html(post), self.user_html())
    }
}

pub fn minutes(seconds: i64) -> String {
    minutes_in(Locale::ZhTw, seconds)
}

pub fn duration(seconds: i64) -> String {
    duration_in(Locale::ZhTw, seconds)
}

/// The raid notice in the group's language, followed by English unless the group already uses English.
pub fn raid_notice_in(locale: Locale) -> String {
    let notice = group(locale).raid_notice;
    if locale == Locale::En {
        notice.to_owned()
    } else {
        format!(
            "{notice}
{}",
            group(Locale::En).raid_notice
        )
    }
}

pub fn raid_notice() -> String {
    raid_notice_in(Locale::ZhTw)
}

pub fn raid_start_card(chat_id: i64, trigger: &str, threshold: Option<usize>) -> String {
    let trigger = match (trigger, threshold) {
        ("minute", Some(n)) => format!("1 分鐘內 {n} 人加入"),
        ("five_minutes", Some(n)) => format!("5 分鐘內 {n} 人加入"),
        ("rate_limit", _) => "驗證提示遭 Telegram 限速".into(),
        _ => "管理員手動開啟".into(),
    };
    format!("🚨 群組 <code>{chat_id}</code> 進入突襲模式：{trigger}")
}

pub fn raid_end_card(chat_id: i64, duration_seconds: i64, joins: i64, removals: i64, bans: i64) -> String {
    let duration = duration(duration_seconds);
    format!(
        "✅ 群組 <code>{chat_id}</code> 結束突襲模式，持續 {duration}。\n加入 {joins} 人｜靜默移出 {removals} 人｜規則封鎖 {bans} 人"
    )
}

pub fn raid_removal_failed(chat_id: i64, user_mention: &str) -> String {
    raid_removal_notice(&format!("<code>{chat_id}</code>"), user_mention)
}

pub(crate) fn raid_removal_review(identity: &CardIdentity) -> String {
    raid_removal_notice(&identity.group_html(None), &identity.user_html())
}

fn raid_removal_notice(group: &str, user_mention: &str) -> String {
    format!("⚠️ 群組 {group} 無法移出突襲期間待處理的 {user_mention}，我已嘗試解除禁言，請管理員手動確認。")
}

pub(crate) fn raid_interim_card(raid: &crate::db::Raid, now: i64) -> String {
    let chat_id = raid.chat_id;
    let elapsed = duration(now.saturating_sub(raid.started_at));
    format!(
        "🚨 群組 <code>{chat_id}</code> 的突襲模式仍在進行，已持續 {elapsed}。\n加入 {} 人｜靜默移出 {} 人｜規則封鎖 {} 人",
        raid.joins, raid.silent_removals, raid.rule_bans
    )
}

pub(crate) fn append_raid_rule_bans(text: &mut String, rules: &[crate::db::join_rules::RaidRuleBans], omitted: usize) {
    for rule in rules {
        let _ = write!(
            text,
            "\n#{} {}｜{} 次",
            rule.rule_id,
            escape(&rule.rule.label()),
            rule.count
        );
    }
    if omitted != 0 {
        let _ = write!(text, "\n另有 {omitted} 條規則未列出。");
    }
}

pub(crate) fn raid_rule_bulk_unban_button(rule: i64) -> String {
    format!("#{rule} 解除本次突襲的封鎖")
}

pub(super) const RAID_ON: &str = "🚨 已手動開啟突襲模式，關閉前不會自動結束。";
pub(super) const RAID_OFF: &str = "✅ 已關閉突襲模式。";
pub(super) const RAID_ALREADY_OFF: &str = "突襲模式本來就沒有開啟。";
pub(super) const RAID_INACTIVE: &str = "突襲模式未開啟。";
pub(super) const RAID_NONE: &str = "目前沒有群組在突襲模式。";
pub(super) const RAID_USAGE: &str = "請用本人帳號輸入 /raid status 查詢。在來源群用 /raid on 或 /raid off，從審核群操作時請在 on 或 off 後加上群組 ID。";

pub(super) fn raid_status(raid: &crate::db::Raid, now: i64, admin_chat: bool) -> String {
    let mode = if raid.manual { "手動" } else { "自動" };
    let elapsed = duration(now.saturating_sub(raid.started_at));
    let mut status = format!(
        "🚨 突襲模式開啟中（{mode}），已持續 {elapsed}。\n加入 {} 人｜靜默移出 {} 人",
        raid.joins, raid.silent_removals
    );
    if admin_chat {
        status = format!("<code>{}</code> {}", raid.chat_id, status.replace('\n', " "));
    }
    status
}

pub fn join_prompt_in(locale: Locale, user_mention: &str, timeout: i64) -> String {
    let timeout = minutes_in(locale, timeout);
    render(
        group(locale).join_prompt,
        &[("user", user_mention), ("timeout", &timeout)],
    )
}

pub fn join_prompt_extra_in(locale: Locale, timeout: i64) -> String {
    let timeout = minutes_in(locale, timeout);
    render(group(locale).join_prompt_extra, &[("timeout", &timeout)])
}

pub fn join_prompt_for(group_locale: Locale, member_locale: Locale, user_mention: &str, timeout: i64) -> String {
    let mut text = join_prompt_in(group_locale, user_mention, timeout);
    if member_locale != group_locale {
        text.push_str("\n\n");
        text.push_str(&join_prompt_extra_in(member_locale, timeout));
    }
    text
}

pub fn join_prompt(user_mention: &str, timeout: i64) -> String {
    join_prompt_in(Locale::ZhTw, user_mention, timeout)
}

/// Verify button text for `locale` without the leading shield emoji.
pub fn btn_verify_label(locale: Locale) -> &'static str {
    let raw = group(locale).btn_verify;
    raw.strip_prefix("🛡️ ").unwrap_or(raw)
}

/// Verify button label for a group join prompt.
///
/// Returns the group locale's `btn_verify` unchanged when `member_locale == group_locale`,
/// or `"{group btn_verify} / {member label}"` without repeating the leading emoji when they differ.
pub fn btn_verify_for(group_locale: Locale, member_locale: Locale) -> String {
    let primary = group(group_locale).btn_verify;
    if member_locale == group_locale {
        primary.to_owned()
    } else {
        format!("{primary} / {}", btn_verify_label(member_locale))
    }
}

pub fn join_prompt_review_in(locale: Locale, user_mention: &str) -> String {
    render(group(locale).join_prompt_review, &[("user", user_mention)])
}

pub fn join_prompt_review(user_mention: &str) -> String {
    join_prompt_review_in(Locale::ZhTw, user_mention)
}

pub fn passed_notice_in(locale: Locale, user_mention: &str) -> String {
    render(group(locale).passed_notice, &[("user", user_mention)])
}

pub fn passed_notice(user_mention: &str) -> String {
    passed_notice_in(Locale::ZhTw, user_mention)
}

pub fn failed_notice_in(locale: Locale, user_mention: &str, ban_seconds: i64) -> String {
    let ban_duration = minutes_in(locale, ban_seconds);
    render(
        group(locale).failed_notice,
        &[("user", user_mention), ("ban_duration", &ban_duration)],
    )
}

pub fn failed_notice(user_mention: &str, ban_seconds: i64) -> String {
    failed_notice_in(Locale::ZhTw, user_mention, ban_seconds)
}

pub fn expired_notice_in(locale: Locale, user_mention: &str, ban_seconds: i64) -> String {
    let ban_duration = minutes_in(locale, ban_seconds);
    render(
        group(locale).expired_notice,
        &[("user", user_mention), ("ban_duration", &ban_duration)],
    )
}

pub fn expired_notice(user_mention: &str, ban_seconds: i64) -> String {
    expired_notice_in(Locale::ZhTw, user_mention, ban_seconds)
}

pub fn admin_passed_notice_in(locale: Locale, admin_mention: &str, user_mention: &str) -> String {
    render(
        group(locale).admin_passed_notice,
        &[("admin", admin_mention), ("user", user_mention)],
    )
}

pub fn second_strike_notice_in(locale: Locale, user_mention: &str) -> String {
    render(group(locale).second_strike_notice, &[("user", user_mention)])
}

pub fn second_strike_notice(user_mention: &str) -> String {
    second_strike_notice_in(Locale::ZhTw, user_mention)
}

pub fn admin_passed_notice(admin_mention: &str, user_mention: &str) -> String {
    admin_passed_notice_in(Locale::ZhTw, admin_mention, user_mention)
}

pub fn admin_kicked_notice_in(locale: Locale, admin_mention: &str, user_mention: &str) -> String {
    render(
        group(locale).admin_kicked_notice,
        &[("admin", admin_mention), ("user", user_mention)],
    )
}

pub fn admin_kicked_notice(admin_mention: &str, user_mention: &str) -> String {
    admin_kicked_notice_in(Locale::ZhTw, admin_mention, user_mention)
}

pub fn lift_failed_in(locale: Locale, user_mention: &str) -> String {
    render(group(locale).lift_failed, &[("user", user_mention)])
}

pub fn lift_failed(user_mention: &str) -> String {
    lift_failed_in(Locale::ZhTw, user_mention)
}

pub fn web_review_message_in(locale: Locale, kind: &str) -> &'static str {
    let catalog = group(locale);
    if kind == "direct" {
        catalog.web_review_direct
    } else {
        catalog.web_review_request
    }
}

pub fn web_review_message(kind: &str) -> &'static str {
    web_review_message_in(Locale::ZhTw, kind)
}

pub fn web_already_decided_in(locale: Locale, status: &str) -> &'static str {
    let catalog = group(locale);
    match status {
        "passed" => catalog.web_already_passed,
        "failed" | "expired" => catalog.web_already_ended,
        _ => catalog.web_gone,
    }
}

pub fn web_already_decided(status: &str) -> &'static str {
    web_already_decided_in(Locale::ZhTw, status)
}

pub fn web_failed_in(locale: Locale, ban_seconds: i64) -> String {
    let ban_duration = minutes_in(locale, ban_seconds);
    render(group(locale).web_failed, &[("ban_duration", &ban_duration)])
}

pub fn web_failed(ban_seconds: i64) -> String {
    web_failed_in(Locale::ZhTw, ban_seconds)
}

pub fn private_verify_in(locale: Locale, chat_title: &str, timeout_left: i64) -> String {
    let chat_title = escape(chat_title);
    let timeout = minutes_in(locale, timeout_left.max(1));
    render(
        group(locale).private_verify,
        &[("chat_title", &chat_title), ("timeout", &timeout)],
    )
}

pub fn private_verify(chat_title: &str, timeout_left: i64) -> String {
    private_verify_in(Locale::ZhTw, chat_title, timeout_left)
}

pub fn private_join_request(chat_title: &str, timeout: i64) -> String {
    format!(
        "你申請加入「{}」。\n請在 <b>{}</b>內點下方按鈕完成真人驗證，通過後會自動核准。",
        escape(chat_title),
        minutes(timeout)
    )
}

pub fn private_passed_in(locale: Locale, chat_title: &str) -> String {
    let chat_title = escape(chat_title);
    render(group(locale).private_passed, &[("chat_title", &chat_title)])
}

pub fn private_passed(chat_title: &str) -> String {
    private_passed_in(Locale::ZhTw, chat_title)
}

pub fn private_request_passed(chat_title: &str) -> String {
    format!("✅ 驗證成功！你的入群申請已核准，歡迎加入「{}」。", escape(chat_title))
}

pub fn private_failed_in(locale: Locale, chat_title: &str, ban_seconds: i64) -> String {
    let chat_title = escape(chat_title);
    let ban_duration = minutes_in(locale, ban_seconds);
    render(
        group(locale).private_failed,
        &[("chat_title", &chat_title), ("ban_duration", &ban_duration)],
    )
}

pub fn private_failed(chat_title: &str, ban_seconds: i64) -> String {
    private_failed_in(Locale::ZhTw, chat_title, ban_seconds)
}

pub fn kick_need_days_in(locale: Locale, min_days: i64, days: i64) -> String {
    let catalog = group(locale);
    let min_days_str = min_days.to_string();
    let days_str = days.to_string();
    let min_days_unit = catalog.day_unit(plural_i64(locale, min_days));
    let days_unit = catalog.day_unit(plural_i64(locale, days));
    render(
        catalog.kick_need_days,
        &[
            ("min_days", &min_days_str),
            ("min_days_unit", min_days_unit),
            ("days", &days_str),
            ("days_unit", days_unit),
        ],
    )
}

pub fn kick_need_days(min_days: i64, days: i64) -> String {
    kick_need_days_in(Locale::ZhTw, min_days, days)
}

pub fn kick_target_too_old_in(locale: Locale, target_mention: &str, days: i64, max_days: i64) -> String {
    let catalog = group(locale);
    let days_str = days.to_string();
    let max_days_str = max_days.to_string();
    let days_unit = catalog.day_unit(plural_i64(locale, days));
    let max_days_unit = catalog.day_unit(plural_i64(locale, max_days));
    render(
        catalog.kick_target_too_old,
        &[
            ("target", target_mention),
            ("days", &days_str),
            ("days_unit", days_unit),
            ("max_days", &max_days_str),
            ("max_days_unit", max_days_unit),
        ],
    )
}

pub fn kick_target_too_old(target_mention: &str, days: i64, max_days: i64) -> String {
    kick_target_too_old_in(Locale::ZhTw, target_mention, days, max_days)
}

pub fn kick_cooldown_in(locale: Locale, remaining: i64) -> String {
    let remaining = duration_in(locale, remaining);
    render(group(locale).kick_cooldown, &[("remaining", &remaining)])
}

pub fn kick_cooldown(remaining: i64) -> String {
    kick_cooldown_in(Locale::ZhTw, remaining)
}

pub fn kick_confirm_in(locale: Locale, target_mention: &str) -> String {
    render(group(locale).kick_confirm, &[("target", target_mention)])
}

pub fn kick_confirm(target_mention: &str) -> String {
    kick_confirm_in(Locale::ZhTw, target_mention)
}

fn deleted_notice_in(locale: Locale, deleted: usize) -> String {
    if deleted == 0 {
        String::new()
    } else {
        let catalog = group(locale);
        let count = deleted.to_string();
        let unit = catalog.message_unit(plural_u64(locale, deleted as u64));
        render(catalog.deleted_notice, &[("count", &count), ("unit", unit)])
    }
}

pub fn kick_done_in(locale: Locale, actor_mention: &str, target_mention: &str, deleted: usize) -> String {
    let deleted_notice = deleted_notice_in(locale, deleted);
    render(
        group(locale).kick_done,
        &[
            ("actor", actor_mention),
            ("target", target_mention),
            ("deleted_notice", &deleted_notice),
        ],
    )
}

pub fn kick_done(actor_mention: &str, target_mention: &str, deleted: usize) -> String {
    kick_done_in(Locale::ZhTw, actor_mention, target_mention, deleted)
}

pub fn kick_partial_in(locale: Locale, actor_mention: &str, target_mention: &str) -> String {
    render(
        group(locale).kick_partial,
        &[("actor", actor_mention), ("target", target_mention)],
    )
}

pub fn kick_partial(actor_mention: &str, target_mention: &str) -> String {
    kick_partial_in(Locale::ZhTw, actor_mention, target_mention)
}

pub fn admin_ban_done_in(locale: Locale, target_mention: &str, deleted: usize) -> String {
    let deleted_notice = deleted_notice_in(locale, deleted);
    render(
        group(locale).admin_ban_done,
        &[("target", target_mention), ("deleted_notice", &deleted_notice)],
    )
}

pub fn admin_ban_done(target_mention: &str, deleted: usize) -> String {
    admin_ban_done_in(Locale::ZhTw, target_mention, deleted)
}

pub fn channel_banned_in(locale: Locale, name: &str) -> String {
    let escaped = escape(name);
    render(group(locale).channel_banned, &[("name", &escaped)])
}

pub fn channel_banned(name: &str) -> String {
    channel_banned_in(Locale::ZhTw, name)
}

pub fn kicked_dm(actor_mention: &str, chat_title: &str) -> String {
    format!(
        "你已被 {actor_mention} 移出並封鎖於「{}」。\n如果這是誤會，請聯絡該群組的管理員。",
        escape(chat_title)
    )
}

pub fn unban_unknown(arg: &str) -> String {
    format!(
        "找不到「{}」。\n我只認得在群裡出現過的成員；可以改成回覆對方的訊息，或打 @ 從成員清單點選。",
        escape(arg)
    )
}

pub fn unban_picker_label(name: &str, username: Option<&str>) -> String {
    let text = match username.filter(|name| !name.is_empty()) {
        Some(username) => format!("🔓 {name}（@{username}）"),
        None => format!("🔓 {name}"),
    };
    text.chars().take(60).collect()
}

pub fn unban_done(target: &str) -> String {
    format!("🔓 已解除封鎖 {target}。")
}

pub fn unban_not_banned(target: &str) -> String {
    format!("{target} 目前沒有被封鎖。")
}

pub fn unban_failed(target: &str) -> String {
    format!("解除封鎖 {target} 失敗，請確認我有封鎖成員的權限。")
}

pub fn unban_dm(actor_mention: &str, chat_title: &str) -> String {
    format!("🔓 {actor_mention} 已在「{}」解除你的封鎖。", escape(chat_title))
}

pub fn missing_rights(missing: &[&str]) -> String {
    let labels = missing.join("\n• ");
    format!("⚠️ 我缺少以下管理員權限，入群驗證可能無法正常運作：\n• {labels}")
}

pub const BTN_VERIFY: &str = group(Locale::ZhTw).btn_verify;
pub const BTN_ADMIN_PASS: &str = "✅ 管理員放行";
pub const BTN_ADMIN_KICK: &str = "❎ 管理員移出";
pub const ADMIN_ONLY: &str = group(Locale::ZhTw).admin_only;
pub const SESSION_GONE: &str = "這個驗證已經結束了。";
pub const DONE: &str = "已處理";
pub const BTN_OPEN_APP: &str = group(Locale::ZhTw).btn_open_app;
pub const LINK_INVALID: &str = group(Locale::ZhTw).link_invalid;
pub const LINK_NOT_YOURS: &str = group(Locale::ZhTw).link_not_yours;
pub const ALREADY_PASSED: &str = group(Locale::ZhTw).already_passed;
pub const KICK_NEED_REPLY: &str = group(Locale::ZhTw).kick_need_reply;
pub const KICK_SELF: &str = group(Locale::ZhTw).kick_self;
pub const KICK_BOT_SELF: &str = group(Locale::ZhTw).kick_bot_self;
pub const KICK_TARGET_ADMIN: &str = group(Locale::ZhTw).kick_target_admin;
pub const KICK_UNKNOWN_TARGET: &str = group(Locale::ZhTw).kick_unknown_target;
pub const KICK_CHANNEL_ADMIN_ONLY: &str = group(Locale::ZhTw).kick_channel_admin_only;
pub const KICK_NOT_MEMBER: &str = group(Locale::ZhTw).kick_not_member;
pub const KICK_FAILED: &str = group(Locale::ZhTw).kick_failed;
pub const KICK_TARGET_UNKNOWN_TENURE: &str = group(Locale::ZhTw).kick_target_unknown_tenure;
pub const BTN_KICK_CONFIRM: &str = group(Locale::ZhTw).btn_kick_confirm;
pub const BTN_KICK_CANCEL: &str = group(Locale::ZhTw).btn_kick_cancel;
pub const KICK_NOT_YOURS: &str = group(Locale::ZhTw).kick_not_yours;
pub const KICK_CANCELLED: &str = group(Locale::ZhTw).kick_cancelled;
pub const KICK_STALE: &str = group(Locale::ZhTw).kick_stale;
pub const KICK_EXPIRED: &str = group(Locale::ZhTw).kick_expired;
pub const PERMISSION_DENIED: &str = group(Locale::ZhTw).permission_denied;
pub const ANONYMOUS_MODERATION_DENIED: &str = "匿名管理員中有人沒有封鎖權限，請改用本人帳號操作。";
pub(super) const PICK_OFFER: &str =
    "找不到可核對的帳號。請回覆對方在本群的原訊息輸入 /kick，或在 5 分鐘內私訊選人。選人後仍須確認才會封鎖。";
pub(super) const PICK_OPEN: &str = "私訊選人";
pub(super) const PICK_SELECT: &str = "選擇 Telegram 使用者";
pub(super) const PICK_INVALID: &str = "選人請求已失效，或無法確認帳號、群籍及管理權限。請回原群重新輸入 /kick。";
pub(super) const PICK_REVIEW: &str = "已選擇使用者，尚未封鎖。";
pub(super) const PICK_CONFIRM: &str = "確認永久封鎖";
pub(super) const PICK_PROCESSING: &str = "正在核對群籍與權限。";
pub(super) const PICK_DONE: &str = "已在指定群組永久封鎖這位成員。";
pub(super) const PICK_UNCONFIRMED: &str = "未能確認封鎖成功。請先查看原群的封鎖名單，機器人不會自動重試。";

pub(super) fn pick_prompt(handle: &str) -> String {
    format!(
        "請在下方選擇 <code>@{}</code>。選人清單不限於原群成員，我會再核對帳號與群籍。",
        escape(handle)
    )
}

pub(super) fn pick_preview(title: &str, chat: i64, name: &str, handle: &str, user: i64) -> String {
    format!(
        "<b>請確認永久封鎖對象</b>\n群組：{}（<code>{chat}</code>）\n成員：{}（<code>{user}</code>）\n\
         帳號：<code>@{}</code>\n\n確認後會在上方群組永久封鎖這位成員，並可能刪除對方的訊息。",
        escape(&clean_name(title, chat)),
        escape(&clean_name(name, user)),
        escape(handle)
    )
}

pub(super) const SWEEP_USAGE: &str =
    "輸入 /sweep 選群，或在指令後貼上群組 ID、@群組帳號、公開群網址或私密群訊息連結。邀請連結無法用來辨識群組。";
pub(super) const SWEEP_CHOOSE_SOURCE: &str =
    "請選擇要巡查的群組。只列出這次確認有管理權限的群組，最多顯示 12 個。找不到時可直接貼上群組 ID 或連結。";
pub(super) const SWEEP_SOURCE_NOT_FOUND: &str =
    "這次未能找到可巡查的群組。搜尋範圍有限，請試試 /sweep 加上完整群組 ID。";
pub(super) const SWEEP_SOURCE_SELECTED: &str = "已開始巡查。";
pub(super) const SWEEP_STARTED: &str = "開始巡查，會自動查完已記錄的成員。找到候選人時會送出審核卡。";
pub(super) const SWEEP_INTERRUPTED: &str = "巡查中斷，請稍後用以下指令從中斷處繼續。";
pub(super) const SWEEP_NAVIGATION: &str = "巡查卡導覽";

pub(super) fn sweep_report(chat: i64, examined: usize, candidates: usize, cards: usize, incomplete: usize) -> String {
    let mut text = format!(
        "<b>巡查完成</b>\n來源群：<code>{chat}</code>\n讀取名單：{examined} 人\n候選人：{candidates} 人\n審核卡：{cards} 張\n資料未查完：{incomplete} 人"
    );
    if candidates == 0 && incomplete == 0 {
        text.push_str("\n沒有符合條件的巡查候選。");
    }
    text
}

pub(super) fn sweep_card_label(id: i64) -> String {
    format!("巡查卡 #{id}")
}

pub const UNBAN_USAGE: &str = "用法：/unban 會列出最近的封鎖名單；也可以 /unban @使用者名稱 或 /unban 名字。";
pub const UNBAN_LIST_TITLE: &str = "最近被封鎖的成員，點按鈕解除封鎖：";
pub const UNBAN_LIST_EMPTY: &str = "目前沒有我記錄的封鎖名單。也可以輸入 /unban @使用者名稱 或 /unban 名字。";
pub const UNBAN_PICK: &str = "找到多位符合的成員，請選擇要解除封鎖的人：";
pub(super) const OWNER_UNBAN_USAGE: &str =
    "審核群群主可輸入 <code>/unban 群組ID 使用者ID</code>。請保留群組 ID 開頭的負號。";
pub(super) const OWNER_UNBAN_DENIED: &str = "無法確認跨群解封權限，請用審核群群主的本人帳號操作。";
pub(super) const OWNER_UNBAN_DONE: &str = "已解除指定成員的封鎖。";
pub(super) const OWNER_UNBAN_NOT_BANNED: &str = "指定成員目前未被封鎖。";
pub(super) const OWNER_UNBAN_FAILED: &str = "無法完成解封，請核對群組與成員 ID，以及機器人在該群的權限。";
pub(super) const OWNER_UNBAN_STALE: &str =
    "此按鈕已無法核對目前的封鎖。請確認成員狀態，審核群群主可用 /unban 群組ID 使用者ID 解封。";
pub const ADMIN_ONLY_COMMAND: &str = "只有能封鎖成員的管理員可以操作。";
pub(super) const CENTRAL_KICK_USAGE: &str = concat!(
    "<b>永久封鎖</b>（限審核群群主，且須有來源群封鎖權）\n",
    "直接傳送　<code>/kick 使用者ID</code>（正整數）\n",
    "已確認你或機器人無封鎖權的群組會略過。其餘群組查證完整且只有一個符合時才會直接封鎖。\n",
    "指定來源群　<code>/kick 群組ID 使用者ID</code>（保留群組 ID 的負號）\n",
    "回覆巡查卡　<code>/kick A1 A3</code> 或 <code>/kick 1 2</code>\n",
    "回覆單人廣告審核卡　<code>/kick</code>\n",
    "只處理指定的來源群，並嘗試清除近 48 小時的訊息。"
);
pub(super) const CENTRAL_KICK_DENIED: &str =
    "未執行。請確認審核群群主身分、來源群封鎖權限與成員狀態。使用卡片時請用本人帳號回覆原卡。";

/// Keep each untrusted title on one line and each complete command in its own copyable span.
pub(super) fn central_kick_choices(user: i64, choices: &[(i64, String)], incomplete: bool) -> Vec<String> {
    let reason = if incomplete {
        "部分群組查詢未完成，或無法確認你和機器人的封鎖權限。"
    } else if choices.is_empty() {
        "查無這個帳號可供封鎖的來源群。"
    } else {
        "這個帳號在多個來源群。"
    };
    let mut header = format!("<b>未執行封鎖</b>　使用者 ID {user}\n{reason}");
    if choices.is_empty() {
        if incomplete {
            header.push_str("目前無法確認可操作的來源群。");
        }
        header.push_str("請核對使用者 ID、群組成員狀態和管理權限。");
        return vec![header];
    }
    header.push_str("\n請核對群名與群組 ID，複製其中一行指令，另發新訊息以永久封鎖。");
    let mut pages = Vec::new();
    let mut page = header.clone();
    let mut units = page.encode_utf16().count();
    for (chat, title) in choices {
        let title = clean_name(title, *chat).replace('/', "／");
        let row = format!(
            "\n\n<code>{}</code>\n<code>/kick {chat} {user}</code>",
            escape(display_title(&title))
        );
        let length = row.encode_utf16().count();
        if units + length > 4096 {
            pages.push(page);
            page = header.clone();
            units = page.encode_utf16().count();
        }
        page.push_str(&row);
        units += length;
    }
    pages.push(page);
    pages
}

pub(super) fn central_kick_result(chat: i64, user: i64, deleted: Option<usize>) -> String {
    let outcome = match deleted {
        Some(count) => format!("已永久封鎖，清除 {count} 則訊息。"),
        None => "封鎖結果未確認，請先核對來源群的封鎖名單。".into(),
    };
    format!("{outcome}\n來源群 <code>{chat}</code>　成員 <code>{user}</code>")
}

pub(super) fn central_batch_result(chat: i64, success: usize, skipped: usize, uncertain: usize) -> String {
    let mut result =
        format!("來源群 <code>{chat}</code>\n永久封鎖 {success} 位　略過 {skipped} 位　結果未確認 {uncertain} 位");
    if uncertain > 0 {
        result.push_str("\n請先核對來源群的封鎖名單，再處理未確認的項目。");
    }
    result
}
pub const BTN_REJOIN: &str = "重新加入群組";
pub const ENABLED: &str = group(Locale::ZhTw).enabled;
pub const NOT_ALLOWED_CHAT: &str = group(Locale::ZhTw).not_allowed_chat;

pub const HELP_PRIVATE: &str = group(Locale::ZhTw).help_private;

pub const HELP_GROUP: &str = group(Locale::ZhTw).help_group;

pub(super) fn admin_help(review_group: bool, teaching: bool, learner: bool, auto_teaching: bool) -> String {
    let mut text = String::from("**管理指令**\n\n| 指令 | 用途 |\n| --- | --- |");
    if review_group && teaching {
        text.push_str(
            "\n| `/teachall` | 群主回覆素材，自動辨識並加入黑名單與教學清單 |\n\
             | `/teachall list` | 群主查合併清單 |",
        );
    }
    text.push_str(
        "\n| `/sweep` | 按鈕選群，或加上群名關鍵字搜尋 |\n\
         | `/sweepstatus 巡查編號` | 發起人查進度 |",
    );
    if review_group {
        text.push_str("\n| `/kick 使用者ID` | 限審核群群主，只有一個可處置的來源群時永久封鎖 |");
    } else {
        text.push_str("\n| `/help` | 查看指令 |");
    }
    text.push_str(
        "\n\n\
         巡查限來源群群主或有封鎖權限的管理員，請用本人帳號。輸入 `/sweep 群組ID` 可自動巡完，也可改用 @群組帳號、公開群網址或私密群訊息連結。\n\
         一般群組 ID 請保留負號。超級群組可省略負號或開頭的 -100。中斷時可在完整群組 ID 後加上游標續查。\n\n\
         用按鈕處分已勾選的成員後，未勾選者仍待審。巡查卡會保留到全部處理完或手動略過。",
    );
    if review_group {
        text.push_str(
            "\n\n<details><summary>跨群永久封鎖 · 限審核群群主</summary>\n\n\
             直接傳送 `/kick 使用者ID`，使用者 ID 須為正整數。已確認你或機器人無封鎖權的群組會略過。其餘群組查證完整且只有一個符合時會立即封鎖。若有多群或查詢不全，會列出可確認的群組供選擇。也可直接傳送 `/kick 群組ID 使用者ID` 指定一群。\n\n\
             | 回覆原卡 | 指令 |\n| --- | --- |\n\
             | 人工提名 | `/kick A1 A3` |\n\
             | 一般巡查 | `/kick 1 2` |\n\
             | 單人廣告審核 | `/kick` |\n\n\
             須有來源群封鎖權。只封鎖指令指定的成員，並嘗試清除近 48 小時的訊息。\n\n\
             </details>",
        );
    }
    if review_group && teaching {
        text.push_str(
            "\n\n<details><summary>共用清單 · 限審核群群主</summary>\n\n\
             | 指令 | 用途 |\n| --- | --- |\n\
             | `/teachall 素材` | 自動辨識網址、帳號、簡介或廣告文案 |\n\
             | `/teachall list [頁碼] [關鍵字]` | 用 `/teachall_list` 列出全部，點「私訊查看」讀取原文 |\n\
             | `/teachall remove 編號` | 撤回整份素材 |\n\n\
             也可回覆素材或把指令放在媒體說明開頭。整段文案會比對全文，內含網址不會單獨加入黑名單。要單獨封鎖網址或帳號，請分開提交。\n\n\
             手動與自動收錄的文字、網址、簡介和媒體說明會保留到撤回。附件只存指紋，不保存檔案。僅限現任審核群群主私訊查看原文。\n\n\
             不用決策 API 也能在本機比對。啟用 Gemini 時，素材送交 Google，已有手動評分則沿用。撤回後仍須另行解封。\n\n\
             </details>\n\n\
             <details><summary>表情狀態 · 限審核群群主</summary>\n\n\
             | 指令 | 用途 |\n| --- | --- |\n\
             | `/teachstatus 使用者ID` | 指定目前的表情 |\n\
             | `/teachstatus emoji 表情ID` | 指定單顆表情 |\n\
             | `/teachstatus list` | 用 `/teachstatus_list` 列出全部規則 |\n\
             | `/teachstatus remove 編號` | 撤回規則 |\n\n\
             單靠表情命中只會送審。\n\n</details>",
        );
    }
    if review_group {
        text.push_str(
            "\n\n<details><summary>審核群管理員指令</summary>\n\n\
             | 指令 | 用途 |\n| --- | --- |\n\
             | `/raid status` | 用本人帳號選 `/raid_status` 查看所有突襲中的群組 |\n\
             | `/raid on 群組ID` | `/raid_on` 開啟，須手動關閉 |\n\
             | `/raid off 群組ID` | `/raid_off` 關閉突襲 |\n\
             | `/unban 群組ID 使用者ID` | 跨群解封，限審核群群主 |\n\
             | `/help` | 查看指令 |",
        );
        if learner {
            text.push_str(
                "\n| `/digest` | 產生學習摘要 |\n| `/learned` | 查看已學習的規則 |\n\
                 | `/learned feedback [頁碼]` | 逐群查看自學回饋，限兼任來源群管理員 |",
            );
        }
        text.push_str("\n\n</details>");
    }
    text.push_str(
        "\n\n<details><summary>在來源群操作 · 限有封鎖權限的管理員</summary>\n\n\
         | 指令 | 用途 |\n| --- | --- |\n\
         | `/kick` | 回覆廣告，永久封鎖發送者 |\n\
         | `/unban` | 查看封鎖名單 |\n\
         | `/unban 使用者ID` | 解封指定帳號 |\n\n</details>",
    );
    if auto_teaching {
        text.push_str(
            "\n\n<details><summary>踢人後自動學習 · 僅限已啟用的群組</summary>\n\n\
             具名管理員用 Telegram 或 `/kick` 踢人後，Gemini 優先判讀回覆目標，再看近 48 小時可取得的發言。啟用簡介判讀時，會參考帳號特徵，簡介遮蔽後另評。\n\n\
             | 條件 | 收錄方式 |\n| --- | --- |\n\
             | 達 98% 及刪文門檻 | 本機證據充分才加入黑名單與教學清單 |\n\
             | 達 85% | 明確推銷並導流 |\n\
             | 達 60% | 相似度達 90% 且導流相同 |\n\
             | 達 60% 且換網址 | 群主文案模板完全相同、有商業證據，只進教學清單 |\n\n\
             低於 98% 須達送審門檻，只收完整素材供送審。洗板不單獨收錄，表情另計。\n\n\
             已見正常初版，1 至 60 秒內改成廣告並獲確認，日後相似命中只提示 Gemini。原群解封只撤回該帳號的自動紀錄。\n\n</details>",
        );
    }
    text
}

#[cfg(test)]
fn assert_help_markdown(text: &str) {
    assert!(text.encode_utf16().count() <= 4096);
    assert!(text.starts_with("**") && text.contains("**\n\n| ") && text.contains("`/"));
    let blocks: Vec<_> = text.split("\n\n").collect();
    assert!((3..=5).contains(&blocks[1].lines().skip(2).count()), "{}", blocks[1]);
    let mut folded = false;
    let mut sections = 0;
    for block in blocks {
        if let Some(summary) = block.strip_prefix("<details><summary>") {
            let title = summary.strip_suffix("</summary>").unwrap();
            assert!(!folded && !title.is_empty() && !title.contains(['<', '>', '\n']));
            folded = true;
            sections += 1;
        } else if block == "</details>" {
            assert!(folded);
            folded = false;
        } else {
            assert!(!block.is_empty() && !block.contains(['<', '>', '\\']));
            if block.starts_with('|') {
                assert_eq!(block.lines().nth(1), Some("| --- | --- |"));
                assert!(block.lines().count() >= 3);
                for row in block.lines() {
                    assert!(
                        row.starts_with("| ") && row.ends_with(" |") && row.matches('|').count() == 3,
                        "{row}"
                    );
                    assert_eq!(row.matches('`').count() % 2, 0, "{row}");
                }
            } else {
                assert!(!block.contains('|'));
                assert_eq!(block.matches('`').count() % 2, 0, "{block}");
            }
        }
    }
    assert!(!folded && sections > 0);
}

#[test]
fn central_kick_choices_explain_why_nothing_was_banned() {
    let missing = central_kick_choices(42, &[], false);
    let unknown = central_kick_choices(42, &[], true);
    for pages in [&missing, &unknown] {
        assert_eq!(pages.len(), 1);
        assert!(pages[0].contains("未執行") && pages[0].contains("42"));
        assert!(!pages[0].contains("/kick"));
    }
    assert!(missing[0].contains("查無"));
    assert!(unknown[0].contains("無法確認"));
    let partial = central_kick_choices(42, &[(-100111, String::new())], true);
    assert!(partial[0].contains("查詢未完成") && partial[0].contains("未知群組"));
    assert!(partial[0].contains("<code>/kick -100111 42</code>"));
}

#[test]
fn central_kick_choices_keep_titles_and_commands_together_on_bounded_html_pages() {
    let mut choices = vec![(-100111, "Example <Group> &\n</code>\u{202e}/kick -100555 77".to_owned())];
    choices.extend((1..=40).map(|n| (-100200 - n, "🌐&".repeat(50))));
    let pages = central_kick_choices(42, &choices, false);
    assert!(pages.len() > 1);
    assert!(pages[0].contains("Example &lt;Group&gt; &amp;") && !pages[0].contains('\u{202e}'));
    for page in &pages {
        assert!(page.contains("多個來源群") && page.encode_utf16().count() <= 4096);
        assert_eq!(page.matches("<code>").count(), page.matches("</code>").count());
        assert!(page.ends_with(" 42</code>"));
    }
    let all = pages.join("\n");
    assert_eq!(all.matches("/kick ").count(), choices.len());
    for (chat, _) in choices {
        assert_eq!(
            all.matches(&format!("</code>\n<code>/kick {chat} 42</code>")).count(),
            1
        );
    }
}

#[test]
fn admin_help_fits_one_message_and_lists_only_available_features() {
    let all = admin_help(true, true, true, true);
    for flags in 0..16 {
        let review_group = flags & 1 != 0;
        let teaching = flags & 2 != 0;
        let learner = flags & 4 != 0;
        let auto_teaching = flags & 8 != 0;
        let text = admin_help(review_group, teaching, learner, auto_teaching);
        assert_help_markdown(&text);
        for command in ["/teachall", "/teachstatus", "Google"] {
            assert_eq!(
                text.contains(command),
                review_group && teaching,
                "{command} flags={flags}"
            );
        }
        for command in ["/digest", "/learned", "/learned feedback"] {
            assert_eq!(
                text.contains(command),
                review_group && learner,
                "{command} flags={flags}"
            );
        }
        assert_eq!(text.contains("/raid"), review_group);
        assert_eq!(text.contains("/unban 群組ID"), review_group);
        assert_eq!(text.contains("48 小時"), review_group || auto_teaching);
        for example in ["/kick 使用者ID", "/kick 群組ID 使用者ID", "/kick A1 A3", "/kick 1 2"] {
            assert_eq!(text.contains(example), review_group);
        }
        assert!(text.contains("未勾選") && text.contains("待審") && text.contains("略過"));
        for signal in ["踢人後自動學習", "98%", "85%", "60%", "90%", "換網址", "1 至 60 秒"] {
            assert_eq!(text.contains(signal), auto_teaching, "{signal} flags={flags}");
        }
        assert!(text.contains("永久封鎖") && text.contains("負號") && text.contains("封鎖權限"));
    }
    for command in [
        "/teachall list",
        "/teachall remove 編號",
        "/teachstatus emoji",
        "/teachstatus remove",
        "/digest",
        "/learned",
        "/raid status",
        "/raid on",
        "/raid off",
        "/unban 群組ID",
        "/sweepstatus",
        "/help",
    ] {
        assert!(all.contains(command), "{command}");
    }
    for help in [all.as_str(), TEACH_ALL_HELP] {
        for word in help.split(|c: char| !(c == '/' || c.is_ascii_alphanumeric())) {
            assert!(!matches!(word, "/teach" | "/blacklist" | "/black"), "{word}");
        }
        assert!(!help.contains("remove blacklist") && !help.contains("remove teach"));
    }
    let basic = admin_help(true, false, false, false);
    assert!(!basic.contains("/teach") && !basic.contains("/digest") && !basic.contains("Gemini"));
    let private = admin_help(false, false, false, false);
    assert!(private.contains("/sweep ") && !private.contains("/raid") && !private.contains("/unban 群組ID"));
}

pub const RIGHT_NAMES: [(&str, &str); 3] = [
    ("can_restrict_members", "封鎖使用者（禁言／移出）"),
    ("can_delete_messages", "刪除訊息"),
    ("can_invite_users", "新增成員（處理入群申請用）"),
];

pub const ANONYMOUS_ADMIN: &str = "匿名管理員";
pub const BASIC_GROUP: &str = "⚠️ 一般群組無法個別禁言，請升級為超級群組。";

pub const COMMAND_KICK: &str = "擊落廣告帳號（永久封鎖並刪除他 48 小時內的訊息）";
pub const COMMAND_UNBAN: &str = "管理員：解除封鎖（直接輸入會列出名單）";
pub const COMMAND_HELP_GROUP: &str = "指令說明";
pub const COMMAND_HELP_PRIVATE: &str = "這個機器人在做什麼";

pub const WEB_GONE: &str = group(Locale::ZhTw).web_gone;
pub const WEB_EXPIRED: &str = group(Locale::ZhTw).web_expired;
pub const WEB_AUTH: &str = group(Locale::ZhTw).web_auth;
pub const WEB_NOT_YOURS: &str = group(Locale::ZhTw).web_not_yours;
pub const WEB_STALE: &str = group(Locale::ZhTw).web_stale;
pub const WEB_QUERY: &str = group(Locale::ZhTw).web_query;
pub const WEB_CHAT: &str = group(Locale::ZhTw).web_chat;
pub const WEB_CAP_DOWN: &str = group(Locale::ZhTw).web_cap_down;
pub const WEB_PAGE_TOKEN: &str = group(Locale::ZhTw).web_page_token;
pub const WEB_WAITING_REVIEW: &str = group(Locale::ZhTw).web_waiting_review;
pub const WEB_MISSING_CAP_TOKEN: &str = group(Locale::ZhTw).web_missing_cap_token;
pub const WEB_RESULT_UNBOUND: &str = group(Locale::ZhTw).web_result_unbound;
pub const WEB_RETRY: &str = group(Locale::ZhTw).web_retry;

pub const WEB_BAD_JSON: &str = group(Locale::ZhTw).web_bad_json;
pub const WEB_RATE: &str = group(Locale::ZhTw).web_rate;
pub const WEB_REVIEW_BUSY: &str = group(Locale::ZhTw).web_review_busy;
pub const WEB_SID: &str = group(Locale::ZhTw).web_sid;
pub const WEB_WAITING_ADMIN: &str = group(Locale::ZhTw).web_waiting_admin;
pub const WEB_SIZE: &str = group(Locale::ZhTw).web_size;
pub const WEB_CHALLENGES: &str = group(Locale::ZhTw).web_challenges;
pub const WEB_UNBOUND: &str = group(Locale::ZhTw).web_unbound;

pub(super) const MOD_AUDIT_HEADER: &str = "🔨 廣告來源已封鎖";
pub(super) const MOD_SHADOW_HEADER: &str = "🛡️ 廣告審核（影子模式）";
pub(super) const MOD_REVIEW_HEADER: &str = "🛡️ 廣告審核";
pub const MOD_AUTO_BAN_NOTICE: &str = group(Locale::ZhTw).mod_auto_ban_notice;
pub(super) const MOD_AUTO_DELETED_MUTED: &str = "已刪除訊息並暫時禁言。";
pub(super) const MOD_AUTO_DELETED: &str = "已刪除訊息。";
pub(super) const MOD_AUTO_MUTED: &str = "已暫時禁言，未能刪除訊息。";
pub(super) const MOD_AUTO_FAILED: &str = "自動處理未完成，請管理員確認。";
pub(super) const MOD_ACTION_FAILED: &str = "Telegram 未完成這項操作，請稍後再試。";
pub(super) const MOD_CONFIRM: &str = "🔨 確認廣告";
pub(super) const MOD_LEGIT: &str = "✅ 誤判放行";
pub(super) const MOD_DELETE: &str = "🗑 只刪除";
pub(super) const MOD_MUTE: &str = "🔇 禁言 1 天";
pub(super) const MOD_UNDO: &str = "🔓 誤判解封";

pub(crate) const COMMAND_SWEEP: &str = "選擇群組，巡查已記錄的成員並查看審核卡";
pub(crate) const COMMAND_TEACHALL: &str = "自動辨識網址、帳號、簡介或文案，加入共用黑名單與教學清單";
pub(crate) const COMMAND_TEACHSTATUS: &str = "管理共用表情符號狀態規則，單靠表情命中只會送審";
pub(super) const TEACHING_MIGRATED: &str = "已整合到 <code>/teachall</code>。新指令會同時加入黑名單與教學清單，啟用 Gemini 評分時會把素材送交 Google。本次未處理，請確認後重新送出。";
pub(super) const TEACHING_DENIED: &str = "限私密審核群的現任群主以本人帳號操作。無法核對身分時不會加入樣本。";
pub(super) const TEACHING_SCOPE: &str = "尚未指定唯一的共用群組清單，無法管理樣本。";
pub(super) const TEACHING_INVALID: &str =
    "沒有可用的樣本，或指令格式有誤。請把指令寫在文案或媒體說明開頭，也可以回覆一則未受保護的廣告。";
pub(super) const TEACHING_MEDIA_ERROR: &str =
    "這次無法讀取附件，沒有加入樣本。請確認檔案不超過 8 MiB，影片或聲音不超過 120 秒。";
pub(super) const TEACHING_REPLAY: &str = "這則指令已處理過，未重複執行。";
pub(super) const TEACHING_CHANGED: &str = "原本的黑名單或教學樣本已撤回或更換，本次未寫入。請重新查看清單。";
pub(super) const TEACHING_QUOTE: &str =
    "這則回覆只引用了部分內容，沒有加入樣本。請把要提交的段落直接貼在指令後面，或回覆整則訊息。";
pub(super) const TEACHING_FAILED: &str = "無法確認樣本狀態，請稍後查看清單。";
pub(super) const TEACHING_ORIGINAL_UNAVAILABLE: &str = "無法查看原文。素材可能已撤回、編號已變更，或僅保留指紋。";
pub(super) const TEACHING_BUSY: &str = "指令過於頻繁，請稍後再試。";
pub(super) const TEACHING_WITHDRAWN: &str = "無法確認這筆共用樣本仍有效，本次沒有自動處分。";
pub(super) const TEACH_ALL_HELP: &str = "<b>同時加入共用黑名單與教學樣本</b>\n\
    傳送 <code>/teachall 素材</code>，自動辨識網址、帳號、簡介或廣告文案。也可用 <code>/teachall</code> 回覆整則素材，或放在媒體說明開頭。\n\
    每次一則。附件上限 8 MiB，影音最長 120 秒。提交時不處分任何人。\n\n\
    不需要決策 API 也能保存特徵並在本機比對。黑名單精確命中的廣告貼文可刪文並永久封鎖。\n\
    • 單獨提交網址或帳號，可比對貼文和入群簡介裡的該網址或帳號。\n\
    • 整段文案含聯絡方式時，可比對貼文與入群簡介全文，不會把其中的網址或帳號單獨加入黑名單。\n\
    • 無連結的文字用於比對貼文。若辨識為廣告文案，入群簡介全文精確相符時只送管理員審核。\n\n\
    啟用 Gemini 評分時，會把選定的素材送交 Google。已有手動評分時會沿用，缺少的用途會補上。\n\n\
    <code>/teachall list [頁碼] [關鍵字]</code> 或 <code>/teachall_list</code> 會列出全部結果，每 8 筆一則。指定頁碼只看該頁。搜尋純數字時請先填頁碼，例如 <code>/teachall list 1 123</code>。\n\
    點「私訊查看」可由現任審核群群主讀取原文。手動與自動收錄的文字、網址、簡介和媒體說明會保留到撤回。附件只存指紋，不保存檔案。舊素材可能僅有指紋，原指令連結也可能失效。\n\
    <code>/teachall remove 編號</code> 撤回整份素材。\n\
    已封鎖的帳號仍需另行解封。";
pub(super) const TEACH_STATUS_HELP: &str = "<b>共用表情符號狀態規則</b>\n\
    • 查詢帳號目前的狀態並加入規則 <code>/teachstatus 使用者ID</code>\n\
    • 直接指定狀態 <code>/teachstatus emoji 自訂表情符號ID</code>\n\
    • 查看清單 <code>/teachstatus list</code>\n\
    • 移除規則 <code>/teachstatus remove 編號</code>\n\
    請用純文字傳送指令，ID 和編號都要填數字。單靠表情命中只會送審。\n\
    入群時若精確命中群主指定的表情，且簡介有可見、未獲豁免的網址或 Telegram 聯絡方式，已授權的群組可將簡介全文交給 Gemini 判讀。\n\
    本機確認有明確招攬（含付費徵圖）且 Gemini 分數達門檻，才可依這項規則永久封鎖。分數不足或判讀失敗仍送審。\n\
    群主指定的表情立即生效。管理員手動移除成員時也會自動學習，近 30 天內至少 3 個其他帳號使用同一顆才送審。\n\
    同一表情包中的其他表情，只會在原本就要送審的簡介卡上加註。";
pub(super) const TEACH_STATUS_UNAVAILABLE: &str =
    "無法取得這個帳號目前有效的表情符號狀態，未加入規則。可改用 <code>/teachstatus emoji 自訂表情符號ID</code>。";

pub(super) fn status_saved(rule: i64) -> String {
    format!("已指定共用表情符號狀態規則 #{rule}。\n移除 <code>/teachstatus remove {rule}</code>")
}

pub(super) fn status_removed(rule: i64, removed: bool) -> String {
    if removed {
        format!("已移除表情符號狀態規則 #{rule}。先前的封鎖需另行解除。")
    } else {
        format!("找不到表情符號狀態規則 #{rule}，未變更其他規則。")
    }
}

pub(super) fn status_list(
    rows: &[crate::status::StatusRule],
    page: usize,
    pages: usize,
    icons: &std::collections::HashMap<String, String>,
    custom: bool,
    show_next: bool,
) -> String {
    if pages == 0 {
        return "目前沒有共用表情符號狀態規則。".to_owned();
    }
    if page == 0 || page > pages {
        return format!("共用表情符號狀態規則共有 {pages} 頁，請輸入有效頁碼。");
    }
    let mut text = format!(
        "<b>共用表情符號狀態規則</b> · 第 {page}/{pages} 頁\n自動規則需要近 30 天內至少 3 個其他帳號的移除紀錄。"
    );
    if !custom {
        text.push_str("\n無法顯示自訂表情符號，已改用一般表情符號。");
    }
    for rule in rows {
        let source = if rule.explicit { "群主指定" } else { "自動" };
        text.push('\n');
        match rule.emoji_id.as_deref() {
            None => text.push_str("舊版未留圖示"),
            Some(id) => match icons.get(id) {
                Some(emoji) if custom => {
                    let _ = write!(text, "<tg-emoji emoji-id=\"{id}\">{}</tg-emoji>", escape(emoji));
                }
                Some(emoji) => text.push_str(&escape(emoji)),
                None => text.push_str("圖示暫時無法取得"),
            },
        }
        let _ = write!(text, "　#{} · {source} · 近 30 天 {} 個不同帳號", rule.id, rule.count);
    }
    if show_next && page < pages {
        let _ = write!(text, "\n\n下一頁 <code>/teachstatus list {}</code>", page + 1);
    }
    text.push_str("\n移除 <code>/teachstatus remove 編號</code>");
    text
}

fn sample_type(format: Format) -> &'static str {
    match format {
        Format::Text => "文字",
        Format::Destination => "單一網址／帳號",
        Format::Image => "圖片",
        Format::Video => "影片",
        Format::Audio => "語音或音訊",
    }
}

pub(super) struct TeachingMaterial {
    label: &'static str,
    blacklist_note: &'static str,
}

pub(super) fn teaching_material(signature: &Signature) -> TeachingMaterial {
    let (label, blacklist_note) = match signature.format {
        Format::Destination => (
            sample_type(Format::Destination),
            "貼文和入群簡介都會比對這個網址或帳號。",
        ),
        Format::Text if signature.has_links() => (
            "完整文案（含聯絡方式/目的地）",
            "貼文和入群簡介會比對全文，不會把文案裡的網址或帳號單獨加入黑名單。",
        ),
        Format::Text if signature.plain_bio_review() => (
            "無連結廣告文案",
            "無連結的簡介全文精確相符時，送管理員審核，不會因此自動封鎖。",
        ),
        Format::Text => (sample_type(Format::Text), "這段文字只比對貼文。"),
        media => (sample_type(media), ""),
    };
    TeachingMaterial { label, blacklist_note }
}

fn teaching_assessment(score: Option<f32>, requested: bool) -> String {
    match (score, requested) {
        (Some(value), false) => format!("沿用 Gemini 分數 {value:.4}，未重新送評。"),
        (Some(value), true) => format!("Gemini 樣本分數 {value:.4}。"),
        (None, false) => "未啟用 Gemini 評分，已保留本機特徵。".to_owned(),
        (None, true) => "Gemini 未提供有效分數，已保留本機特徵。".to_owned(),
    }
}

#[test]
fn teaching_assessment_distinguishes_local_saves_from_unscored_requests() {
    assert_eq!(teaching_assessment(None, false), "未啟用 Gemini 評分，已保留本機特徵。");
    assert_eq!(
        teaching_assessment(None, true),
        "Gemini 未提供有效分數，已保留本機特徵。"
    );
    assert_eq!(
        teaching_assessment(Some(0.0), false),
        "沿用 Gemini 分數 0.0000，未重新送評。"
    );
    assert_eq!(teaching_assessment(Some(0.5), true), "Gemini 樣本分數 0.5000。");
}

pub(super) fn teaching_pair_saved(
    (blacklist_id, blacklist_added): (i64, bool),
    (teach_id, teach_added): (i64, bool),
    material: TeachingMaterial,
    score: Option<f32>,
    groups: usize,
    requested: bool,
) -> String {
    let id = blacklist_id.max(teach_id);
    let state = match (blacklist_added, teach_added) {
        (true, true) => "已加入黑名單與教學清單",
        (true, false) => "已有教學樣本，已補上黑名單",
        (false, true) => "已有黑名單紀錄，已補上教學樣本",
        (false, false) => "兩種用途都已在清單中，未重複新增",
    };
    let mut text = format!(
        "<b>合併編號 #{id}</b> · {} · {groups} 群共用\n{state}。\n{}\n\
         黑名單獨立生效，精確命中的廣告貼文可刪文並永久封鎖，相似內容送審。",
        material.label,
        teaching_assessment(score, requested)
    );
    text.push_str(material.blacklist_note);
    let _ = write!(text, "\n\n撤回整份素材 <code>/teachall remove {id}</code>");
    text
}

pub(super) fn teaching_pair_list(
    admin: i64,
    bot_username: &str,
    total: usize,
    items: &[crate::db::TeachingListItem],
    page: usize,
    searching: bool,
    show_next: bool,
) -> String {
    if total == 0 {
        return if searching {
            "查無符合的原文。僅有指紋的素材可能無法用關鍵字找到，請用 <code>/teachall list</code> 查看清單。".to_owned()
        } else {
            "共用清單目前沒有素材。".to_owned()
        };
    }
    let pages = total.div_ceil(8);
    if page == 0 || page > pages {
        return format!("合併清單共有 {pages} 頁，請輸入有效頁碼。");
    }
    let mut text = format!("<b>共用素材合併清單</b> · {total} 筆 · 第 {page}/{pages} 頁");
    let source = |command: Option<i64>| match command {
        None => "踢出後自動收錄".to_owned(),
        Some(id) => match group_url(admin, None, Some(id)) {
            Some(url) if url.starts_with("https://t.me/c/") => format!("<a href=\"{url}\">手動原指令</a>"),
            _ => "手動".to_owned(),
        },
    };
    for item in items {
        let _ = write!(text, "\n\n<b>#{}　{}</b>", item.id, sample_type(item.format));
        if !item.has_original {
            text.push_str(" · 僅指紋");
        } else if super::targets::valid_public_handle(bot_username) {
            let _ = write!(
                text,
                " · <a href=\"https://t.me/{bot_username}?start=material_{}\">私訊查看</a>",
                item.id
            );
        }
        if item.blacklist_id.is_some() {
            let _ = write!(text, "\n黑名單 · {}", source(item.blacklist_command));
        }
        if item.teach_id.is_some() {
            let _ = write!(text, "\n教學 · {}", source(item.teach_command));
            if let Some(score) = item.score {
                let _ = write!(text, " · Gemini {score:.4}");
            } else {
                text.push_str(" · 未評分");
            }
            if item.blacklist_id.is_none() && item.score.is_none_or(|score| score < crate::moderation::BAN_FLOOR) {
                text.push_str(" · 僅送審");
            }
        }
        let _ = write!(text, "\n自動來源 {} · 手動重複 {} 次", item.sources, item.duplicates);
        if !item.variant_ids.is_empty() {
            text.push_str("\n同系列 ");
            for (index, id) in item.variant_ids.iter().enumerate() {
                if index > 0 {
                    text.push('、');
                }
                let _ = write!(text, "#{id}");
            }
            if item.variants > item.variant_ids.len() {
                let _ = write!(text, "（共 {} 筆）", item.variants);
            }
        }
    }
    text.push_str("\n\n自動來源依群組與帳號分開計算。手動重複次數從新版開始統計。");
    if show_next && page < pages {
        let suffix = if searching { " 關鍵字" } else { "" };
        let _ = write!(text, "\n下一頁 <code>/teachall list {}{suffix}</code>", page + 1);
    }
    text.push_str("\n撤回整份素材 <code>/teachall remove 編號</code>，先前的封鎖需另行解除。");
    text
}

// Telegram plain text, with link previews disabled by send_plain_message.
pub(super) fn teaching_original_parts(id: i64, original: &Original) -> Vec<String> {
    let label = match original.kind.as_str() {
        "destination" => "網址／帳號",
        "bio" => "簡介",
        "caption" => "媒體說明",
        _ => "文字",
    };
    let mut part = format!("共用素材 #{id} · {label}\n\n");
    let mut units = part.encode_utf16().count();
    let mut parts = Vec::new();
    let urls = if original.urls.is_empty() {
        String::new()
    } else {
        format!("\n\n相關網址或帳號\n{}", original.urls.join("\n"))
    };
    for ch in original.body.chars().chain(urls.chars()) {
        if units + ch.len_utf16() > 4096 {
            parts.push(part);
            part = format!("共用素材 #{id} · {label}（續）\n\n");
            units = part.encode_utf16().count();
        }
        part.push(ch);
        units += ch.len_utf16();
    }
    parts.push(part);
    parts
}

#[test]
fn private_material_splits_on_utf16_boundaries_without_interpreting_markup() {
    let original = Original {
        kind: "bio".into(),
        body: format!("<b>Example</b> {}", "🌿".repeat(4096)),
        urls: vec!["https://example.org/?a=1&b=2".into()],
    };
    let pages = teaching_original_parts(42, &original);
    assert!(pages.len() > 1 && pages.iter().all(|s| s.encode_utf16().count() <= 4096));
    let content = pages
        .iter()
        .map(|s| s.split_once("\n\n").unwrap().1)
        .collect::<String>();
    assert_eq!(
        content,
        format!("{}\n\n相關網址或帳號\n{}", original.body, original.urls[0])
    );
}

#[test]
fn combined_teaching_page_has_bounded_original_links_and_direct_variants() {
    let items: Vec<_> = (0..8)
        .map(|_| crate::db::TeachingListItem {
            id: i64::MAX,
            blacklist_id: Some(i64::MAX - 1),
            teach_id: Some(i64::MAX),
            blacklist_command: Some(i64::MAX - 1),
            teach_command: Some(i64::MAX),
            format: Format::Destination,
            score: Some(1.0),
            sources: usize::MAX,
            variants: usize::MAX,
            variant_ids: vec![i64::MAX - 2, i64::MAX - 3, i64::MAX - 4],
            duplicates: usize::MAX,
            has_original: true,
        })
        .collect();
    let bot = "a".repeat(32);
    let page = teaching_pair_list(-1001234567890, &bot, usize::MAX, &items, 1, true, true);
    assert!(page.encode_utf16().count() <= 4096);
    assert!(!page.contains("黑名單 #") && !page.contains("教學 #"));
    assert_eq!(page.matches("/teachall remove ").count(), 1);
    assert_eq!(page.matches("私訊查看").count(), 8);
    assert!(page.contains(&format!("https://t.me/{bot}?start=material_{}", i64::MAX)));
    assert!(page.contains("/teachall list 2 關鍵字"));
    let no_link = teaching_pair_list(-1001234567890, "", usize::MAX, &items, 1, false, true);
    assert!(!no_link.contains("?start=material_") && no_link.contains("手動原指令"));
    assert!(page.contains(&format!(
        "<a href=\"https://t.me/c/1234567890/{}\">手動原指令</a>",
        i64::MAX
    )));
    assert!(page.contains(&format!(
        "同系列 #{}、#{}、#{}（共 {} 筆）",
        i64::MAX - 2,
        i64::MAX - 3,
        i64::MAX - 4,
        usize::MAX
    )));
}

pub(super) fn teaching_pair_removed(id: i64, removed: bool) -> String {
    if removed {
        format!("已撤回合併編號 #{id}。各群不再用這份素材比對黑名單或教學樣本。先前的封鎖需另行解除。")
    } else {
        format!("找不到合併編號 #{id}，請用 <code>/teachall list</code> 查看目前的編號。")
    }
}

fn moderation_tenure(tenure: Tenure) -> &'static str {
    match tenure {
        Tenure::New => "新成員",
        Tenure::Recent => "近期加入",
        Tenure::Established => "一般成員",
        Tenure::Veteran => "資深或已核准",
        Tenure::Unknown => "入群時間未知",
    }
}

fn moderation_media_link(case: &Case, authored: &Authored) -> Option<String> {
    if case.action == "review"
        && case
            .reasons
            .iter()
            .any(|r| r.code == "media_only" || (authored.has_media && r.code.starts_with("manual_")))
        && let Some(chat) = case
            .chat_id
            .to_string()
            .strip_prefix("-100")
            .filter(|id| !id.is_empty())
    {
        return Some(format!(
            "<a href=\"https://t.me/c/{chat}/{}\">查看原始媒體</a>",
            case.message_id
        ));
    }
    None
}

fn moderation_content(authored: &Authored) -> impl Iterator<Item = (&'static str, &str)> {
    [
        ("訊息", Some(authored.text.as_str())),
        ("引用", authored.quote_text.as_deref()),
        ("外部回覆", authored.external_reply_text.as_deref()),
    ]
    .into_iter()
    .filter_map(|(label, content)| Some((label, content.filter(|text| !text.is_empty())?)))
}

fn moderation_reason(code: &str) -> &'static str {
    match code {
        "lexicon" => "廣告用詞",
        "cloud_offer" => "雲端資源銷售及導流",
        "decision_ban" => "廣告證據與 Gemini 判斷一致",
        "manual_blacklist" => "命中共用黑名單，編號",
        "manual_teach" => "命中群主提供的教學樣本，編號",
        "manual_similar" => "與群主提供的樣本相似，編號",
        "feedback_review_only" => "本群自學訊息比對",
        "media_only" => "僅依媒體內容送審",
        "media_judge" => "媒體判斷",
        "media_unavailable" => "媒體暫時無法讀取，請查看原始訊息",
        "confirmed_media" => "管理員曾確認相同媒體",
        "destination" => "宣傳連結或帳號",
        "contact_card" => "聯絡人名片",
        "carrier_only" => "僅因附帶內容送審",
        "profile_pointer" | "profile_pointer_review_only" => "引導查看個人檔案",
        "dest_bot" => "機器人連結",
        "frame" => "以符號強調連結",
        "edit_introduced" => "編輯後新增內容",
        "reply_discussion" => "回覆討論",
        "active_member" => "活躍成員",
        "tenure_new" => "新成員",
        "tenure_veteran" => "資深或已核准",
        "account_scan" => "個人資料曾出現已確認的宣傳目標",
        "warning_cap" => "訊息包含警示語境",
        "confirmed_dest" => "符合已確認的宣傳目標",
        "provisional_dest" => "符合待確認的宣傳目標",
        "fp_confirmed" => "符合已確認的訊息指紋",
        "fp_confirmed_body" => "編輯成已確認的廣告本文",
        "post_and_leave" => "發文後 10 秒內自行退群",
        "shared_confirmation" => "其他群組已確認",
        "fp_provisional" => "符合待確認的訊息指紋",
        "campaign" => "多個帳號宣傳相同目標",
        "judge" => "模型判斷",
        "judge_refused" => "模型未提供判斷",
        _ => "其他判斷依據",
    }
}

pub(super) fn moderation_card(
    case: &Case,
    identity: &CardIdentity,
    authored: &Authored,
    tenure: Tenure,
    edit_age_secs: Option<i64>,
    heading: &str,
    note: Option<&str>,
) -> String {
    let mut text = format!(
        "<b>{heading}</b> #{}\n{}\n訊息 <code>{}</code>　{}　分數 <b>{:.1}</b>",
        case.id,
        identity.html_at((case.state == "open" && case.action == "review").then_some(case.message_id)),
        case.message_id,
        moderation_tenure(tenure),
        case.score,
    );
    if let Some(seconds) = edit_age_secs {
        let _ = write!(text, "\n發出後 {seconds} 秒編輯");
    }
    if let Some(note) = note {
        let _ = write!(text, "\n{note}");
    }
    if let Some(link) = moderation_media_link(case, authored) {
        let _ = write!(text, "\n{link}");
    }
    for (label, content) in moderation_content(authored) {
        let _ = write!(text, "\n\n{label}\n<code>{}</code>", moderation_evidence(content, 300));
    }
    if !case.reasons.is_empty() {
        text.push_str("\n\n判斷依據");
    }
    for reason in case.reasons.iter().take(10) {
        let label = moderation_reason(&reason.code);
        let _ = write!(
            text,
            "\n• {label} {:+.1}　<code>{}</code>",
            reason.points,
            moderation_evidence(&reason.evidence, 100),
        );
    }
    text
}

fn gemini_score(reason: &crate::spam::Reason) -> Option<f32> {
    let value = match reason.code.as_str() {
        "judge" => reason.evidence.strip_prefix("gemini: ")?,
        "media_judge" => {
            let (mime, value) = reason.evidence.strip_prefix("Gemini ")?.split_once(' ')?;
            if !mime.contains('/') {
                return None;
            }
            value
        }
        _ => return None,
    };
    value.parse::<f32>().ok().filter(|p| (0.0..=1.0).contains(p))
}

/// Telegram Rich Markdown. Only fixed labels and parsed numbers enter the table.
/// Keep untrusted strings inside escaped HTML blocks, including multiline excerpts.
pub(super) fn rich_moderation_card(
    case: &Case,
    identity: &CardIdentity,
    authored: &Authored,
    tenure: Tenure,
    edit_age_secs: Option<i64>,
    heading: &str,
    note: Option<&str>,
) -> String {
    let post = (case.state == "open" && case.action == "review").then_some(case.message_id);
    let primary = case
        .reasons
        .first()
        .map_or("待管理員確認", |r| moderation_reason(&r.code));
    let mut text = format!(
        "<p><b>{}</b> #{}</p>\n\n<p>群組 {}</p>\n\n<p>對象 {}</p>\n\n<p><b>{} · {:.1} 分</b></p>",
        escape(heading),
        case.id,
        identity.group_html(post),
        identity.user_html(),
        primary.trim_end_matches("，編號"),
        case.score,
    );
    if let Some(note) = note {
        let _ = write!(text, "\n\n<p>{}</p>", escape(note));
    }
    if let Some(link) = moderation_media_link(case, authored) {
        let _ = write!(text, "\n\n<p>{link}</p>");
    }
    text.push_str("\n\n| 指標 | 數值 |\n| --- | ---: |");
    for code in ["judge", "media_judge"] {
        if let Some(p) = case.reasons.iter().filter(|r| r.code == code).find_map(gemini_score) {
            if code == "judge" {
                let _ = write!(text, "\n| Gemini 文字 | {:.0}% |", p * 100.0);
            } else {
                let _ = write!(text, "\n| Gemini 媒體 | {:.1}% |", p * 100.0);
            }
        }
    }
    let mut factors: Vec<_> = case
        .reasons
        .iter()
        .filter(|r| r.points.is_finite() && r.points != 0.0)
        .collect();
    factors.sort_by(|a, b| b.points.abs().total_cmp(&a.points.abs()));
    // Keep a mitigating factor visible even when several positive scores outweigh it.
    if let Some(index) = factors.iter().position(|r| r.points < 0.0).filter(|&i| i > 2) {
        factors.swap(2, index);
    }
    for reason in factors.into_iter().take(3) {
        let label = match reason.code.as_str() {
            "account_scan" => "個人資料命中",
            "confirmed_dest" => "已確認目標",
            "provisional_dest" => "待確認目標",
            "fp_confirmed" | "fp_confirmed_body" => "已確認指紋",
            "fp_provisional" => "待確認指紋",
            "campaign" => "多帳號宣傳",
            "warning_cap" => "警示語境",
            code => moderation_reason(code),
        };
        let _ = write!(text, "\n| {label} | {:+.1} |", reason.points);
    }
    let _ = write!(text, "\n| 成員狀態 | {} |", moderation_tenure(tenure));
    if let Some(seconds) = edit_age_secs {
        let _ = write!(text, "\n| 編輯時間 | 發出後 {seconds} 秒 |");
    }
    let _ = write!(text, "\n| 訊息編號 | {} |", case.message_id);

    let mut content = moderation_content(authored).peekable();
    if content.peek().is_some() {
        text.push_str("\n\n<details><summary>審核內容</summary>");
        for (label, raw) in content {
            let _ = write!(
                text,
                "\n<p><b>{label}</b></p>\n<pre>{}</pre>",
                moderation_evidence(raw, 300)
            );
        }
        text.push_str("\n</details>");
    }
    if !case.reasons.is_empty() {
        text.push_str("\n\n<details><summary>判斷依據</summary>");
        for reason in case.reasons.iter().take(10) {
            let _ = write!(
                text,
                "\n<p><b>{}</b>　{:+.1}</p>\n<pre>{}</pre>",
                moderation_reason(&reason.code),
                reason.points,
                moderation_evidence(&reason.evidence, 100),
            );
        }
        text.push_str("\n</details>");
    }
    text
}

pub(crate) enum ProfileSignal {
    Feedback(crate::feedback::Rule),
    Name(NameMatch),
    Sale,
    Recruitment,
    ListedReference,
    Sample {
        id: i64,
        material: i64,
        status: Option<i64>,
    },
    Status {
        rule: i64,
        warning: bool,
    },
}

pub(crate) fn profile_review_card(
    identity: &CardIdentity,
    signal: ProfileSignal,
    same_pack: bool,
    seconds: i64,
) -> String {
    let wait = minutes(seconds);
    let reason = match signal {
        ProfileSignal::Feedback(rule) => {
            return format!(
                "<b>入群個人檔案待審核</b>\n{}\n本群自學組合僅送審，請核對帳號後再決定。\n{}\n永久封鎖會一併撤回訊息。\n成員目前已禁言，{wait}後若無人處理將改用一般驗證。",
                identity.html(),
                feedback::rule_line(rule),
            );
        }
        ProfileSignal::Name(hit) => {
            let detail;
            let reason = match hit {
                NameMatch::Promo => "顯示名稱含有疑似招攬非法交易的詞組。",
                NameMatch::Repeated => "過去 30 天內，管理員曾從本群移出至少兩個使用相同名稱的其他帳號。",
                NameMatch::SameAvatar => "這個名稱和入群時的大頭貼，與過去 30 天內管理員從本群移出的另一個帳號相符。",
                NameMatch::Pattern(pattern) => {
                    let shape = if pattern.caps {
                        "長串大寫英文字母"
                    } else {
                        "多個英文單字"
                    };
                    let handle = if pattern.username {
                        "有使用者名稱"
                    } else {
                        "沒有使用者名稱"
                    };
                    let bio = match pattern.bio {
                        0 => "沒有簡介",
                        3 => "簡介含連結或帳號",
                        5 => "簡介含廣告詞",
                        7 => "簡介含廣告詞及連結或帳號",
                        _ => "有一般簡介",
                    };
                    detail = format!(
                        "過去 30 天內，本群管理員移出的 {} 個帳號也符合這組特徵。\n名稱為{shape}、{handle}、僅一張大頭貼、{bio}。\n只比對照片數量，未比對長相。",
                        pattern.accounts
                    );
                    &detail
                }
            };
            return format!(
                "<b>入群名稱待審核</b>\n{}\n{reason}\n請核對帳號後再決定。永久封鎖會一併撤回訊息。\n成員目前已禁言，{wait}後若無人處理將改用一般驗證。",
                identity.html()
            );
        }
        ProfileSignal::Sale => "簡介疑似含有商品推銷與聯絡方式。",
        ProfileSignal::Recruitment => "簡介疑似含有招攬交易或加入社群。",
        ProfileSignal::ListedReference => "簡介提及黑名單中的連結或帳號，但可能只是引用或防詐提醒。",
        ProfileSignal::Sample { material, status, .. } => {
            let extra = status.map_or_else(String::new, |rule| format!("\n表情符號狀態符合共用規則 #{rule}。"));
            return format!(
                "<b>入群簡介待審核</b>\n{}\n簡介文案符合共用樣本 #{material}。{extra}\n請核對簡介和聯絡方式後再決定。永久封鎖會一併撤回訊息。\n成員目前已禁言，{wait}後若無人處理將改用一般驗證。",
                identity.html()
            );
        }
        ProfileSignal::Status { rule, warning } => {
            let caution = if warning {
                "簡介提及黑名單中的連結或帳號，但可能只是引用或防詐提醒。\n"
            } else {
                ""
            };
            return format!(
                "<b>入群狀態待審核</b>\n{}\n表情符號狀態符合共用規則 #{rule}。\n{caution}請核對帳號與簡介後再決定。永久封鎖會一併撤回訊息。\n成員目前已禁言，{wait}後若無人處理將改用一般驗證。",
                identity.html()
            );
        }
    };
    let note = if same_pack {
        "與群主指定的狀態表情來自同一表情包，僅供參考。\n"
    } else {
        ""
    };
    format!(
        "<b>入群簡介待審核</b>\n{}\n{reason}\n{note}請核對成員簡介後再決定。永久封鎖會一併撤回訊息。\n成員目前已禁言，{wait}後若無人處理將改用一般驗證。",
        identity.html()
    )
}

pub(crate) const PROFILE_RELEASE_QUEUED: &str = "已受理放行，等待 Telegram 更新權限。";

pub(crate) fn feedback_message_reason() -> String {
    "本群曾確認為廣告的重複或相似訊息，僅送審。".to_owned()
}

pub(crate) fn profile_decision_result(identity: &CardIdentity, result: &str) -> String {
    format!("{}\n{result}", identity.html())
}

pub(crate) enum ProfileBanSource {
    Configured,
    LearnedName(crate::learner_features::name::learned::Match),
    Shared { material: Option<i64>, rotated: bool },
    Status(i64),
    Offer,
}

pub(crate) fn profile_decision_notice(identity: &CardIdentity, confirmed: bool, source: ProfileBanSource) -> String {
    let source = match source {
        ProfileBanSource::Configured => {
            "新成員的簡介命中系統設定的黑名單（<code>GATE_BIO_DENYLIST</code>）。".to_owned()
        }
        ProfileBanSource::LearnedName(hit) => {
            use crate::learner_features::name::learned::Kind;
            let pattern = match hit.kind {
                Kind::Fragment => "姓名片段",
                Kind::Shape => "姓名結構與個人檔案",
            };
            format!(
                "命中本群自學的{pattern}。近 30 天有 {} 個不同帳號遭管理員拒絕，分布於 {} 個 UTC 日期，對照組無人符合。",
                hit.accounts, hit.days
            )
        }
        ProfileBanSource::Shared { material, rotated } => {
            let number = material.map_or_else(|| "（編號暫時無法查詢）".to_owned(), |id| format!(" #{id}"));
            let reason = if rotated {
                "簡介文案相符但聯絡方式不同，且達到 Gemini 判斷門檻。"
            } else {
                "簡介全文、連結或帳號命中共用黑名單。"
            };
            format!("共用素材{number}（<code>/teachall list</code>）\n{reason}")
        }
        ProfileBanSource::Status(rule) => format!(
            "表情符號狀態符合共用規則 #{rule}（<code>/teachstatus list</code>），且簡介符合廣告條件並達到 Gemini 判斷門檻。"
        ),
        ProfileBanSource::Offer => "新成員的簡介同時命中廣告條件和 Gemini 判斷門檻。".to_owned(),
    };
    let status = if confirmed {
        format!(
            "已永久封鎖並要求 Telegram 撤回訊息。已刪除的訊息無法復原。\n若有誤判，原群管理員可在原群使用 /unban，審核群群主可複製以下指令解封。\n<code>/unban {} {}</code>",
            identity.chat_id, identity.user_id
        )
    } else {
        "Telegram 尚未確認封鎖結果。請查看原群的最近操作與成員權限。".to_owned()
    };
    format!("{source}\n{}\n{status}", identity.html())
}

fn moderation_evidence(content: &str, limit: usize) -> String {
    let input: String = content.chars().take(limit).collect();
    let safe: String = input
        .replace('@', "＠")
        .replace('.', "[.]")
        .chars()
        .take(limit)
        .collect();
    escape(&safe)
}

pub(super) fn moderation_done(original: &str) -> String {
    format!("{}\n\n<b>{DONE}</b>", escape(utf16_prefix(original, 4000)))
}

/// Telegram callbacks contain visible text and entities, not the original HTML.
/// Rebuild only the bound identity header. Never re-enable links inside evidence.
pub(super) fn named_moderation_done(
    message: &crate::tg::types::Message,
    case: &Case,
    keep_post: bool,
) -> Option<String> {
    let mut lines = message.text.as_deref()?.splitn(4, '\n');
    let heading = lines.next()?;
    let title = lines
        .next()?
        .strip_prefix("群組 ")?
        .strip_suffix(&format!(" {}", case.chat_id))?;
    let name = lines
        .next()?
        .strip_prefix("對象 ")?
        .strip_suffix(&format!(" {}", case.user_id))?;
    let offset = heading.encode_utf16().count() + "\n群組 ".encode_utf16().count();
    let username = message
        .entities
        .iter()
        .find(|e| e.kind == "text_link" && e.offset == offset && e.length == title.encode_utf16().count())
        .and_then(|e| e.url.as_deref())
        .and_then(|url| url.strip_prefix("https://t.me/"));
    let identity = CardIdentity::new(case.chat_id, title, case.user_id, name).with_group_username(username);
    let mut text = format!(
        "{}\n{}",
        escape(utf16_prefix(heading, 100)),
        // A successful review does not bring back a post already deleted by an earlier tier.
        identity.html_at((keep_post && case.action == "review" && case.state == "open").then_some(case.message_id))
    );
    if let Some(tail) = lines.next() {
        let _ = write!(text, "\n{}", escape(utf16_prefix(tail, 3650)));
    }
    let _ = write!(text, "\n\n<b>{DONE}</b>");
    Some(text)
}

/// Recognize only the original ID-only header, using the already authorized case.
pub(super) fn legacy_moderation_body<'a>(original: &'a str, case: &Case) -> Option<(&'a str, &'a str)> {
    let (heading, body) = original.split_once('\n')?;
    let prefix = format!(
        "群組 {}　訊息 {}\n對象 {}　",
        case.chat_id, case.message_id, case.user_id
    );
    Some((heading, body.strip_prefix(&prefix)?))
}

pub(super) fn legacy_moderation_done(heading: &str, tail: &str, message_id: i64, identity: &CardIdentity) -> String {
    format!(
        "{}\n{}\n訊息 <code>{message_id}</code>　{}\n\n<b>{DONE}</b>",
        escape(utf16_prefix(heading, 100)),
        identity.html(),
        escape(utf16_prefix(tail, 3600)),
    )
}

pub(crate) const COMMAND_DIGEST: &str = "產生廣告模式學習摘要";
pub(crate) const COMMAND_LEARNED: &str = "查看已學習的廣告規則";
pub(super) const LEARNER_OFF: &str = "學習功能未啟用。";
pub(super) const LEARNER_ANONYMOUS: &str = "無法以匿名身分使用學習功能，請改以具名管理員帳號操作。";
pub(super) const LEARNER_STALE: &str = "這個按鈕已失效。";
pub(super) const LEARNER_RETRY: &str = "資料已更新，請再試一次。";

pub(super) fn learner_evidence(content: &str, limit: usize) -> String {
    content
        .chars()
        .take(limit)
        .collect::<String>()
        .replace('@', "＠")
        .replace('.', "[.]")
        .replace(':', "：")
        .chars()
        .take(limit)
        .collect()
}

pub(super) fn utf16_prefix(text: &str, limit: usize) -> &str {
    let mut remaining = limit;
    for (index, ch) in text.char_indices() {
        if ch.len_utf16() > remaining {
            return &text[..index];
        }
        remaining -= ch.len_utf16();
    }
    text
}

pub(crate) fn learner_digest(
    summary: &str,
    proposals: &[crate::db::learner::Proposal],
    features: &[crate::feature_rules::Proposal],
    metrics: &crate::db::learner::Metrics,
    evidence_accounts: [usize; 4],
    control_accounts: [usize; 3],
    join_profiles: [usize; 2],
) -> String {
    use crate::spam::learned::Pattern;
    let mixed = !features.is_empty();
    let mut text = String::from("📝 廣告模式學習摘要");
    if !summary.trim().is_empty() {
        let summary = learner_evidence(summary, 160);
        let _ = write!(text, "\n{}", if mixed { utf16_prefix(&summary, 160) } else { &summary });
    }
    for (index, proposal) in proposals.iter().enumerate() {
        let kind = match proposal.pattern {
            Pattern::Term { .. } => "字詞",
            Pattern::Template { .. } => "樣板",
        };
        let pattern = learner_evidence(&proposal.pattern.display(), 140);
        let rationale = learner_evidence(&proposal.rationale, 120);
        let _ = write!(
            text,
            "\n\n{}. {kind} {}（{}）\n{}\n來源涵蓋 {} 位發言者、{} 個聊天室\n命中已確認廣告 {} 則（{} 位發言者）、已判定正常 0 則、固定語料負樣本 0 則",
            index + 1,
            if mixed { utf16_prefix(&pattern, 100) } else { &pattern },
            proposal.category,
            if mixed {
                utf16_prefix(&rationale, 100)
            } else {
                &rationale
            },
            proposal.senders,
            proposal.chats,
            proposal.positives,
            proposal.senders,
        );
    }
    if !features.is_empty() {
        text.push_str("\n\n特徵規則提案");
    }
    for (index, proposal) in features.iter().enumerate() {
        let counts = &proposal.candidate.counts;
        let _ = write!(
            text,
            "\n\n{}. {}\n管理員處置命中 {} 人｜一般 {}/{}｜可信任 {}/{}",
            proposals.len() + index + 1,
            proposal.candidate.rule.label(),
            counts.accounts,
            counts.baseline_hits,
            counts.baseline_known,
            counts.trusted_hits,
            counts.trusted_known
        );
        if counts.positive_known != 0 {
            let _ = write!(
                text,
                "\n管理員處置命中 {}/{} 筆｜{} 天｜相對一般組 {:.2} 倍",
                counts.positive_hits, counts.positive_known, counts.positive_days, counts.lift
            );
        }
        let verification = &counts.verification;
        if verification.known != 0 {
            let _ = write!(
                text,
                "\n反覆驗證失敗帳號的特徵命中 {}/{} 人｜{} 天｜相對一般組 {:.2} 倍",
                verification.hits, verification.known, verification.days, verification.lift
            );
        }
        let unstarted = &counts.unstarted_timeout;
        if unstarted.known != 0 {
            let _ = write!(
                text,
                "\n逾時未開始驗證帳號的特徵命中 {}/{} 人｜{} 天｜相對一般組 {:.2} 倍",
                unstarted.hits, unstarted.known, unstarted.days, unstarted.lift
            );
        }
        let raid = &counts.raid_join;
        if raid.known != 0 {
            let _ = write!(
                text,
                "\n突襲期間加入帳號的特徵命中 {}/{} 人｜{} 天｜相對一般組 {:.2} 倍",
                raid.hits, raid.known, raid.days, raid.lift
            );
        }
        if verification.known != 0 || unstarted.known != 0 {
            text.push_str("\n驗證結果反映帳號特徵相似性，供管理員審查。");
        } else {
            let rationale = learner_evidence(&proposal.rationale, 120);
            let _ = write!(text, "\n{}", utf16_prefix(&rationale, 120));
        }
    }
    // Leave room for the evidence, diagnostics, and later candidate status updates.
    const CHAT_BREAKDOWN_LIMIT: usize = 4096 - 192;
    let mut footer = String::new();
    append_learner_evidence(&mut footer, evidence_accounts);
    append_learner_control_accounts(&mut footer, control_accounts);
    append_learner_join_profiles(&mut footer, join_profiles);
    let _ = write!(
        footer,
        "\n\n近 7 天：正樣本 {} 則、負樣本 {} 則、影子命中 {} 則、新增且仍在影子模式的規則 {} 條。",
        metrics.positives, metrics.negatives, metrics.hits, metrics.shadow_rules
    );
    let body_limit = CHAT_BREAKDOWN_LIMIT - footer.encode_utf16().count();
    text.truncate(utf16_prefix(&text, body_limit).len());
    text.push_str(&footer);
    let mut remaining = CHAT_BREAKDOWN_LIMIT.saturating_sub(text.encode_utf16().count());
    for (index, proposal) in features.iter().enumerate() {
        let counts = &proposal.candidate.counts;
        let has_verification = counts.verification.known != 0;
        let has_unstarted = counts.unstarted_timeout.known != 0;
        let has_raid = counts.raid_join.known != 0;
        let mut chats = std::collections::BTreeMap::new();
        for (&chat, &(p, b, t)) in &counts.chats {
            if p + b + t != 0 {
                chats.insert(chat, [p, b, t, 0, 0, 0]);
            }
        }
        for (&chat, &hits) in &counts.verification.chats {
            if hits != 0 {
                chats.entry(chat).or_default()[3] = hits;
            }
        }
        for (&chat, &hits) in &counts.unstarted_timeout.chats {
            if hits != 0 {
                chats.entry(chat).or_default()[4] = hits;
            }
        }
        for (&chat, &hits) in &counts.raid_join.chats {
            if hits != 0 {
                chats.entry(chat).or_default()[5] = hits;
            }
        }
        let count = chats.len();
        let verification_column = if has_verification { "／驗證失敗" } else { "" };
        let unstarted_column = if has_unstarted { "／逾時未驗證" } else { "" };
        let raid_column = if has_raid { "／突襲加入" } else { "" };
        let header = format!(
            "\n\n提案 {} 各群命中（管理員處置／一般／可信任{verification_column}{unstarted_column}{raid_column}，{count} 群）",
            proposals.len() + index + 1
        );
        let mut lines = header;
        for (chat, [p, b, t, v, u, r]) in chats.iter().take(4) {
            let _ = write!(lines, "\n{chat}　{p}／{b}／{t}");
            if has_verification {
                let _ = write!(lines, "／{v}");
            }
            if has_unstarted {
                let _ = write!(lines, "／{u}");
            }
            if has_raid {
                let _ = write!(lines, "／{r}");
            }
        }
        if count > 4 {
            let [p, b, t, v, u, r] = chats.values().skip(4).fold([0; 6], |mut totals, hits| {
                for (total, hit) in totals.iter_mut().zip(hits) {
                    *total += hit;
                }
                totals
            });
            let _ = write!(lines, "\n其餘 {} 群　{p}／{b}／{t}", count - 4);
            if has_verification {
                let _ = write!(lines, "／{v}");
            }
            if has_unstarted {
                let _ = write!(lines, "／{u}");
            }
            if has_raid {
                let _ = write!(lines, "／{r}");
            }
        }
        let size = lines.encode_utf16().count();
        if size <= remaining {
            text.push_str(&lines);
            remaining -= size;
        }
    }
    text
}

pub(crate) fn append_learner_evidence(
    text: &mut String,
    [
        moderator_accounts,
        verification_accounts,
        unstarted_accounts,
        raid_accounts,
    ]: [usize; 4],
) {
    if moderator_accounts == 0 && verification_accounts == 0 && unstarted_accounts == 0 && raid_accounts == 0 {
        return;
    }
    let _ = write!(
        text,
        "\n\n近 30 天證據群組：管理員移出 {} 人、反覆驗證失敗 {} 人、逾時未開始驗證 {} 人、突襲加入 {} 人。",
        moderator_accounts, verification_accounts, unstarted_accounts, raid_accounts
    );
}

pub(crate) fn append_learner_control_accounts(text: &mut String, [passers, trusted, baseline]: [usize; 3]) {
    let _ = write!(
        text,
        "\n對照組（近 30 天，依帳號去重）：通過驗證 {} 人、可信任 {} 人、一般 {} 人",
        passers, trusted, baseline
    );
}

pub(crate) fn append_learner_join_profiles(text: &mut String, [completed, direct_gated]: [usize; 2]) {
    let _ = write!(
        text,
        "\n入群時已查到個人檔案特徵：{}/{} 人（近 30 天）",
        completed, direct_gated
    );
}

pub(crate) fn learner_diagnostics(minimum: usize, info: &crate::learner::Diagnostics) -> String {
    format!(
        "學習診斷\n觀察期間內的正樣本：{} 則\n不同發言者：{} 位（每項提案至少需 {} 位）\nAPI：{}\n收到提案：{} 項\n排除：格式或長度 {}、常見用詞 {}、重複 {}、樣本不足 {}、命中正常樣本 {}、命中固定語料負樣本 {}\n可供審查：{} 項\n個人檔案查詢因佇列已滿而略過：{} 筆",
        info.positives,
        info.senders,
        minimum,
        info.api,
        info.received,
        info.validity,
        info.stoplist,
        info.duplicate,
        info.support,
        info.negative,
        info.hard_negative,
        info.offered,
        info.profile_queue_dropped,
    )
}

pub(super) fn learner_rule_state(state: &str) -> &str {
    match state {
        "shadow" => "影子模式",
        "active" => "已啟用",
        "expired" => "已到期",
        "suspended" => "已暫停",
        "disabled" => "已停用",
        "rejected" => "已拒絕",
        "vetoed" => "命中正常樣本，已排除",
        "duplicate" => "已有相同規則",
        _ => "待處理",
    }
}

pub(crate) fn avatar_hint(style: crate::avatar_model::Style, w: crate::avatar_weights::Weight) -> String {
    let label = match style {
        crate::avatar_model::Style::Anime => "動漫",
        crate::avatar_model::Style::Real => "非動漫",
    };
    let reason = match w.points.cmp(&0) {
        std::cmp::Ordering::Greater => "本群移除組較常見",
        std::cmp::Ordering::Less => "本群對照組較常見",
        std::cmp::Ordering::Equal => return format!("{label}頭貼，樣本不足或差異不明，排序權重 0"),
    };
    format!("{label}頭貼，{reason}，排序權重 {:+}", w.points)
}

pub(super) fn append_avatar_summary(
    summary: &mut String,
    limit: usize,
    chat: i64,
    anime: crate::avatar_weights::Weight,
    real: crate::avatar_weights::Weight,
) -> bool {
    let mut row = String::new();
    if summary.is_empty() {
        row.push_str(
            "\n\n近 30 天頭貼風格（移除／放行／一般人數）\n\
             每人一票，排除本人。證據不足歸零，僅供排序。",
        );
    }
    let _ = write!(row, "\n群組 {chat}");
    for (label, w) in [("動漫", anime), ("非動漫", real)] {
        let sign = if w.points > 0 { "+" } else { "" };
        let _ = write!(
            row,
            "\n{label} {}/{}/{}，權重 {sign}{}",
            w.removed, w.released, w.regular, w.points
        );
    }
    if summary.encode_utf16().count() + row.encode_utf16().count() > limit {
        return false;
    }
    summary.push_str(&row);
    true
}

pub(super) fn append_emoji_progress(
    summary: &mut String,
    limit: usize,
    chat: i64,
    lookback: i64,
    progress: [Option<crate::join_rules::EmojiProgress>; 2],
    coverage: Option<crate::db::control_coverage::ControlCoverage>,
    activity: Option<crate::join_rules::ChatActivity>,
) -> bool {
    use crate::feature_rules::{MIN_ACCOUNTS, MIN_TRUSTED};
    let mut row = String::new();
    if summary.is_empty() {
        let _ = write!(
            row,
            "\n\n📊 表情符號學習進度（組合前，達標不代表啟用）\n\
            近 {lookback} 天同圖案移出最多者。一般含同期驗證首發及近 30 天正常發言者。可信任及通過採近 30 天，按人去重，資格可重疊。"
        );
    }
    let _ = write!(row, "\n群組 {chat}");
    let crate::join_rules::ChatActivity { target, enforced, .. } = activity.unwrap_or_default();
    if let Some(a) = activity {
        let _ = write!(
            row,
            "\n近 30 天發言 {} 人、通過滿一天 {} 人（篩除風險前）",
            a.speakers, a.passers
        );
    }
    if let Some(a) = activity.filter(|a| a.history_since.is_some()) {
        let _ = write!(
            row,
            "\n歷史回算（實測 {} 小時），提案達標即可開始影子觀察。\n\
             目標一般 {}、成熟通過 {} 人，影子至少 72 小時，新命中 {} 個不同帳號。\n\
             實測與影子同步計時，啟用前依實測複核。既有規則暫維持一般 {}、成熟 {}、影子 {}。",
            a.hours,
            target.baseline,
            target.mature,
            target.shadow_accounts(),
            enforced.baseline,
            enforced.mature,
            enforced.shadow_accounts(),
        );
    } else {
        if let Some(a) = activity
            && target != enforced
        {
            let _ = write!(
                row,
                "\n連續觀測 {}/72 小時，滿 72 小時才採用目標（一般 {}、成熟通過 {}），目標影子新命中 {} 個不同帳號。\n自動封鎖目前仍需一般 {}、成熟通過 {} 人。",
                a.hours,
                target.baseline,
                target.mature,
                target.shadow_accounts(),
                enforced.baseline,
                enforced.mature
            );
        } else {
            let _ = write!(
                row,
                "\n現行門檻為一般 {}、成熟通過 {} 人。",
                enforced.baseline, enforced.mature
            );
        }
        let _ = write!(
            row,
            "影子觀察仍需 72 小時，新命中 {} 個不同帳號。",
            enforced.shadow_accounts()
        );
    }
    for (label, counts) in ["姓名序列", "表情狀態"].into_iter().zip(progress) {
        if let Some(c) = counts {
            let _ = write!(
                row,
                "\n{label} 移出 {}/{MIN_ACCOUNTS} 人、{}/2 天，一般 {}/{}、可信任 {}/{MIN_TRUSTED}、通過 {}/{}",
                c.accounts, c.days, c.baseline, target.baseline, c.trusted, c.mature, target.mature
            );
        }
    }
    if let Some(c) = coverage {
        let _ = write!(
            row,
            "\n近 30 天補查 {} 人（非門檻人數），確無狀態 {}、狀態未知 {}、頭貼分類 {}",
            c.checked, c.absent, c.unknown, c.classified
        );
    }
    if summary.encode_utf16().count() + row.encode_utf16().count() > limit {
        return false;
    }
    summary.push_str(&row);
    true
}

pub(super) fn learner_rule_list(page: &crate::db::learner::RulePage) -> String {
    let mut text = format!(
        "📋 已學習的規則（第 {}／{} 頁）\n影子比對與送審：{}",
        page.page + 1,
        page.pages,
        if page.paused { "已暫停" } else { "已開啟" }
    );
    if page.rules.is_empty() && page.features.is_empty() && page.joins.is_empty() {
        text.push_str("\n目前沒有規則。");
    }
    for rule in &page.features {
        let _ = write!(
            text,
            "\n\n特徵 #{} {}（{}）\n影子命中 {} 筆（可信任 {} 筆），後續經確認的廣告或管理員移除 {} 筆、放行或撤銷 {} 筆",
            rule.id,
            rule.label,
            learner_rule_state(&rule.state),
            rule.hits,
            rule.trusted,
            rule.positive,
            rule.cleared
        );
    }
    for rule in &page.rules {
        let _ = write!(
            text,
            "\n\n#{} {}（{}）\n影子命中 {} 則，後續確認廣告 {} 則、放行或撤銷 {} 則",
            rule.id,
            learner_evidence(&rule.pattern.display(), 140),
            learner_rule_state(&rule.state),
            rule.hits,
            rule.confirmed,
            rule.cleared
        );
        if rule.state == "active" || rule.active_hits != 0 || rule.cards != 0 || rule.not_ad != 0 {
            let _ = write!(
                text,
                "\n啟用命中 {} 則，審查卡 {} 張，累計確認廣告 {} 則、非廣告 {} 則",
                rule.active_hits, rule.cards, rule.confirmed, rule.not_ad
            );
        }
        if rule.shadow_blocked && rule.state == "shadow" {
            text.push_str("\n常見於一般成員，未自動啟用");
        }
    }
    for rule in &page.joins {
        join_rule_list_entry(&mut text, rule);
    }
    text
}

pub(crate) fn join_rule_list_entry(text: &mut String, rule: &crate::db::join_rules::ListedRule) {
    let _ = write!(
        text,
        "\n\n入群規則 #{} {}（{}）\n影子命中 {} 個帳號",
        rule.id,
        rule.rule.label(),
        learner_rule_state(&rule.state),
        rule.shadow_accounts,
    );
}

pub(crate) const JOIN_RULE_UNBAN_BUTTON: &str = "🔓 誤判解封";
pub(crate) const JOIN_RULE_BULK_UNBAN_BUTTON: &str = "🔓 解封近 24 小時的封鎖";
pub(crate) const JOIN_RULE_APPEAL_UNBAN_BUTTON: &str = "🔓 解除封鎖";
pub(crate) const JOIN_RULE_APPROVE_BUTTON: &str = "✅ 提前啟用";
pub(crate) const JOIN_RULE_DISABLE_BUTTON: &str = "⛔ 停用";
pub(crate) const JOIN_RULE_REOBSERVE_BUTTON: &str = "🔄 重新觀察";
pub(crate) const JOIN_RULE_UNBAN_REASON: &str = "管理員解除了它的封鎖";
pub(crate) const JOIN_RULE_LEGIT_REASON: &str = "它命中的帳號後來被判定為正常";
pub(crate) const JOIN_RULE_HOLDOUT_REASON: &str = "保留對照的成員通過了驗證";

pub(crate) fn join_rule_spike_reason(bans: i64, shadow_rate: f64) -> String {
    format!("封鎖速度異常（每小時 {bans} 個，影子期間平均 {shadow_rate:.1} 個）")
}

pub(crate) fn join_rule_raid_ceiling_reason(bans: i64, ceiling: i64) -> String {
    format!("達到突襲封鎖上限（近 60 分鐘跨群組封鎖 {bans} 個不同帳號，上限 {ceiling} 個）")
}

pub(crate) fn join_rule_idle(id: i64) -> String {
    format!("💤 入群規則 #{id} 已 14 天沒有命中，回到影子模式。")
}

pub(crate) fn join_rule_bulk_unban(id: i64, raid_scoped: bool, n: usize, kept: usize, failed: usize) -> String {
    let scope = if raid_scoped {
        "在本次突襲中"
    } else {
        "近 24 小時"
    };
    let mut text =
        format!("🔓 已解除入群規則 #{id} {scope}的 {n} 筆封鎖（{kept} 筆另有管理員封鎖或你無權解除，維持不變）。");
    if failed > 0 {
        let _ = write!(text, "另有 {failed} 筆暫時無法確認權限，未解除，請稍後再試。");
    }
    text
}

pub(crate) fn join_rule_rollback_failed(id: i64, identity: &CardIdentity) -> String {
    format!(
        "⚠️ 入群規則 #{id} 已封鎖成員\n{}\n無法記錄也無法自動解除，請用 /unban {} 手動處理。",
        identity.html(),
        identity.user_id
    )
}

pub(crate) const JOIN_REVIEW_BAN: &str = "永久封鎖";
pub(crate) const JOIN_REVIEW_RELEASE: &str = "放行";
pub(crate) const JOIN_REVIEW_DECLINED: &str = "Telegram 未接受封鎖。";
pub(crate) const JOIN_REVIEW_UNKNOWN: &str = "無法確認封鎖是否生效。";
pub(super) const JOIN_REVIEW_UNRECORDED: &str = "Telegram 已接受封鎖，但本機記錄失敗。若為誤判，請在群組使用 /unban。";
pub(super) const JOIN_REVIEW_RELEASE_FAILED: &str = "無法完成放行，請確認成員狀態。";

pub(crate) fn join_rule_review(rule: i64, identity: &CardIdentity) -> String {
    format!(
        "入群規則封鎖待處理\n{}\n規則 #<code>{rule}</code>\n請確認是否永久封鎖或放行。",
        identity.html()
    )
}

pub(super) fn join_rule_review_decided(identity: &CardIdentity, actor: &str, ban: bool) -> String {
    let result = match ban {
        true => format!("{actor} 已永久封鎖此成員。"),
        false => format!("{actor} 已放行此成員，並給予 24 小時豁免。"),
    };
    format!("{}\n{result}", identity.html())
}

pub(crate) fn join_rule_appeal(id: i64, identity: &CardIdentity, labels: &str) -> String {
    format!(
        "📨 入群規則 #{id} 封鎖的帳號提出申訴\n{}\n條件：{labels}",
        identity.html()
    )
}

pub(crate) fn join_rule_ban_notice(
    id: i64,
    identity: &CardIdentity,
    rule: crate::join_rules::JoinRule,
    evidence: Option<crate::join_rules::EvidenceGroup>,
) -> String {
    let source = evidence.map_or("不詳", |group| group.label());
    format!(
        "🚫 入群規則 #{id} 已自動永久封鎖成員\n{}\n\
         驗證前同時符合：{}\n規則學習來源：{source}\n\
         若審核群已開放學習指令，輸入 /learned 可查閱「入群規則 #{id}」。\n\
         若為誤判，請按「誤判解封」。解封後會立即暫停這條規則。",
        identity.html(),
        escape(&rule.label())
    )
}

pub(crate) fn join_rule_notice_unbanned(id: i64, identity: &CardIdentity) -> String {
    format!("🔓 已解除封鎖，入群規則 #{id} 已暫停。\n{}", identity.html())
}

pub(crate) fn join_rule_activated(
    id: i64,
    labels: &str,
    hits: i64,
    removed: i64,
    mature_passers: i64,
    floors: crate::join_rules::ControlFloors,
) -> String {
    format!(
        "✅ 入群規則 #{id} 已啟用\n條件：{labels}\n影子期間新命中 {hits}/{} 個不同帳號｜相符的管理員移出 {removed} 個｜通過驗證滿 24 小時、無風險旗標且特徵已知 {mature_passers}/{} 人｜所有對照命中 0\n符合條件的新成員會在驗證前直接被永久封鎖。",
        floors.shadow_accounts(),
        floors.mature
    )
}

pub(crate) fn join_rule_approved(id: i64) -> String {
    format!("✅ 入群規則 #{id} 已由管理員提前啟用。")
}

pub(crate) fn join_rule_disabled(id: i64) -> String {
    format!("⛔ 入群規則 #{id} 已停用。")
}

pub(crate) fn join_rule_reobserved(id: i64) -> String {
    format!("🔄 入群規則 #{id} 已回到影子模式重新觀察。")
}

pub(crate) fn join_rule_approval_refused(id: i64) -> String {
    format!("入群規則 #{id} 目前命中對照組成員，無法啟用。")
}

pub(crate) fn join_rule_suspended(id: i64, reason: &str) -> String {
    format!("⏸️ 入群規則 #{id} 已暫停：{reason}")
}

pub(crate) fn join_rule_holdout_review(id: i64) -> String {
    format!(
        "🧪 入群規則 #{id} 回到影子模式：{JOIN_RULE_HOLDOUT_REASON}。\n\
         若真人管理員在通過後 24 小時內從同一群組移出該成員，系統會重新檢查啟用條件。所有待複查的通過紀錄都獲得確認，且規則仍符合啟用條件時，才會自動恢復。到期仍無法恢復時，規則會暫停。"
    )
}

pub(crate) fn join_rule_holdout_resumed(id: i64) -> String {
    format!("✅ 入群規則 #{id} 已恢復啟用：保留對照複查均已確認，且規則仍符合啟用條件。")
}

pub(crate) fn join_rule_announcement(id: i64, proposal: &crate::join_rules::Proposal) -> String {
    format!(
        "🧪 入群規則 #{id} 進入影子模式\n條件：{labels}\n證據：{group}｜{accounts} 個帳號、{days} 天｜相對一般組 {lift:.2} 倍\n特徵已知的對照 {controls} 人（可信任成員、驗證滿 24 小時且無風險旗標的通過者）｜所有對照命中 0｜一般 {baseline_hits}/{baseline_known}\n影子模式只記錄可能命中的入群，不會封鎖任何人。",
        labels = proposal.rule.label(),
        group = proposal.group.label(),
        accounts = proposal.counts.accounts,
        days = proposal.counts.days,
        lift = proposal.counts.lift,
        controls = proposal.counts.controls,
        baseline_hits = proposal.counts.baseline_hits,
        baseline_known = proposal.counts.baseline_known,
    )
}

pub(crate) fn join_rules_diagnostics(shadow: i64, diagnostics: &crate::join_rules::Diagnostics) -> String {
    format!(
        "\n\n入群規則：影子 {shadow} 條｜候選 {candidates} 組，通過全部門檻 {passed} 組\n未通過：對照命中 {g_control}、證據不足 {g_support}、提升倍數 {g_lift}、一般組 {g_baseline}、可信任不足 {g_trusted}",
        candidates = diagnostics.candidates,
        passed = diagnostics.passed,
        g_control = diagnostics.g_control,
        g_support = diagnostics.g_support,
        g_lift = diagnostics.g_lift,
        g_baseline = diagnostics.g_baseline,
        g_trusted = diagnostics.g_trusted,
    )
}

fn stored_learner_header(chat: i64, message: i64, sender: i64) -> String {
    format!("學習規則審查\n群組 {chat}　訊息 {message}\n對象 {sender}\n\n")
}

/// Keep names out of the learner outbox, including for existing queued cards.
pub(super) fn named_learner_card(identity: &CardIdentity, message: i64, rendered: &str) -> String {
    let header = stored_learner_header(identity.chat_id, message, identity.user_id);
    let Some(body) = rendered.strip_prefix(&header) else {
        return rendered.to_owned();
    };
    format!(
        "學習規則審查\n群組 {}\n對象 {}\n訊息 {message}\n\n{body}",
        identity.chat_plain(),
        identity.user_plain()
    )
}

pub(crate) fn learner_review_card(
    chat: i64,
    message: i64,
    sender: i64,
    excerpt: &str,
    rules: &[(i64, String)],
    count: usize,
) -> String {
    let excerpt = learner_evidence(excerpt, 300);
    let mut text = stored_learner_header(chat, message, sender);
    let _ = write!(text, "訊息\n{excerpt}\n\n命中學習規則");
    for (id, pattern) in rules {
        let _ = write!(text, "\n• #{id} {}", learner_evidence(pattern, 48));
    }
    if count > rules.len() {
        let _ = write!(text, "\n另有 {} 條規則命中", count - rules.len());
    }
    text.push_str("\n\n此訊息未經一般審核處置，因命中學習規則而送審");
    text
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::db::learner::Metrics;
    use crate::feature_rules::{Candidate, Conjunction, Counts, Proposal};
    use crate::locale::ALL;
    use crate::spam::Reason;

    fn review_case() -> Case {
        let reason = |code: &str, points, evidence: &str| Reason {
            code: code.into(),
            points,
            evidence: evidence.into(),
        };
        Case {
            id: 42,
            chat_id: 0,
            user_id: 0,
            message_id: 128,
            revision: 2,
            score: 6.0,
            reasons: vec![
                reason("edit_introduced", 3.0, "原本是問候，編輯後加入推銷內容。"),
                reason("lexicon", 2.0, "代開會員、季繳優惠"),
                reason("tenure_new", 1.0, "入群未滿一天"),
                reason("judge", 0.0, "gemini: 0.87"),
            ],
            action: "review".into(),
            state: "open".into(),
            card_chat_id: None,
            card_message_id: None,
            created_at: 1,
            decided_by: None,
            decided_at: None,
        }
    }

    #[test]
    fn rich_moderation_card_demo() {
        let case = review_case();
        let identity = CardIdentity::new(case.chat_id, "示範交流社", case.user_id, "示範成員");
        let authored = Authored {
            text: "本週代開會員有季繳優惠，想瞭解方案請私訊。".into(),
            quote_text: Some("有人知道會員方案怎麼選嗎？".into()),
            ..Default::default()
        };
        let card = rich_moderation_card(
            &case,
            &identity,
            &authored,
            Tenure::New,
            Some(45),
            "🛡️ 廣告審核 · 示範・非真實案件",
            None,
        );
        assert!(card.starts_with("<p><b>🛡️ 廣告審核 · 示範・非真實案件</b> #42</p>\n\n<p>群組 "));
        assert!(card.contains("<p><b>編輯後新增內容 · 6.0 分</b></p>"));
        assert!(card.contains("| 指標 | 數值 |\n| --- | ---: |\n| Gemini 文字 | 87% |"));
        assert!(card.contains("| 編輯時間 | 發出後 45 秒 |"));
        assert_eq!(card.matches("<details><summary>").count(), 2);
        assert!(!card.contains("href=") && !card.contains("://") && !card.contains('@'));
        println!("RICH_MODERATION_CARD_DEMO={}", serde_json::to_string(&card).unwrap());
    }

    #[test]
    fn rich_moderation_card_keeps_untrusted_text_out_of_tables_and_markup() {
        let mut case = review_case();
        case.chat_id = -1001234567890;
        case.user_id = 42;
        let injection = "</pre></details>\n\n| x | y |\n[link](https://example.org) @example_shop <a href=\"fake\">";
        case.reasons[3].evidence = format!("gemini: 0.99 | {injection}");
        case.reasons.push(Reason {
            code: "media_judge".into(),
            points: 0.0,
            evidence: "Gemini image/jpeg 0.925".into(),
        });
        case.reasons.push(Reason {
            code: "warning_cap".into(),
            points: -0.5,
            evidence: "證".repeat(110),
        });
        let identity = CardIdentity::new(case.chat_id, "群名 </p> & |", case.user_id, "成員 <X>");
        let authored = Authored {
            text: injection.into(),
            quote_text: Some("引".repeat(310)),
            external_reply_text: Some("另一則回覆".into()),
            ..Default::default()
        };
        let card = rich_moderation_card(
            &case,
            &identity,
            &authored,
            Tenure::Recent,
            None,
            MOD_REVIEW_HEADER,
            Some(MOD_AUTO_FAILED),
        );
        assert!(card.contains("<p>群組 <a href=\"https://t.me/c/1234567890/128\">群名 &lt;/p&gt; &amp; |</a>"));
        assert!(card.contains("<p>對象 <a href=\"tg://user?id=42\">成員 &lt;X&gt;</a>"));
        assert!(card.contains(MOD_AUTO_FAILED));
        let (summary, details) = card.split_once("<details><summary>審核內容</summary>").unwrap();
        assert!(summary.contains("| Gemini 媒體 | 92.5% |") && summary.contains("| 警示語境 | -0.5 |"));
        assert!(!summary.contains("Gemini 文字") && !summary.contains("| x |") && !summary.contains("編輯時間"));
        assert!(details.contains("&lt;/pre&gt;&lt;/details&gt;") && details.contains("＠example_shop"));
        assert!(details.contains("example[.]org") && !details.contains("<a href="));
        assert!(details.contains("<p><b>外部回覆</b></p>\n<pre>另一則回覆</pre>"));
        assert!(details.contains("<details><summary>判斷依據</summary>"));
        assert_eq!(details.matches("</details>").count(), 2);
        assert!(details.contains(&format!("<pre>{}</pre>", "引".repeat(300))));
        assert!(details.contains(&format!("<pre>{}</pre>", "證".repeat(100))));
    }

    #[test]
    fn rich_media_only_reviews_keep_the_original_link_and_limit_evidence() {
        let mut case = review_case();
        case.chat_id = -1001234567890;
        case.reasons = vec![
            Reason {
                code: "media_only".into(),
                points: 0.0,
                evidence: "Gemini".into()
            };
            11
        ];
        let identity = CardIdentity::new(case.chat_id, "Example Group", case.user_id, "示範成員");
        let authored = Authored {
            has_media: true,
            ..Default::default()
        };
        let card = rich_moderation_card(
            &case,
            &identity,
            &authored,
            Tenure::Unknown,
            None,
            MOD_REVIEW_HEADER,
            None,
        );
        assert!(card.contains("<a href=\"https://t.me/c/1234567890/128\">查看原始媒體</a>"));
        assert_eq!(card.matches("<pre>Gemini</pre>").count(), 10);
        assert!(!card.contains("<summary>審核內容</summary>"));
        let legacy = moderation_card(
            &case,
            &identity,
            &authored,
            Tenure::Unknown,
            None,
            MOD_REVIEW_HEADER,
            None,
        );
        assert!(legacy.contains("查看原始媒體") && !legacy.contains("<details>"));
    }

    #[test]
    fn automatic_samples_identify_the_source_without_a_fake_command_link() {
        let sample = crate::db::TeachingListItem {
            id: 7,
            blacklist_id: None,
            teach_id: Some(7),
            blacklist_command: None,
            teach_command: None,
            format: Format::Text,
            score: Some(0.99),
            sources: 1,
            variants: 0,
            variant_ids: Vec::new(),
            duplicates: 0,
            has_original: false,
        };
        let text = teaching_pair_list(-1001234567890, "gate_bot", 1, &[sample], 1, false, true);
        assert!(text.contains("教學 · 踢出後自動收錄"));
        assert!(text.contains("僅指紋"));
        assert_eq!(text.matches("#7").count(), 1);
        assert!(!text.contains("原指令") && !text.contains("href="));
    }

    #[test]
    fn group_link_on_review_completion_never_points_to_an_automatically_deleted_post() {
        let mut case = Case {
            id: 1,
            chat_id: -1001234567890,
            user_id: 42,
            message_id: 77,
            revision: 1,
            score: 5.0,
            reasons: Vec::new(),
            action: "review".into(),
            state: "open".into(),
            card_chat_id: Some(-100111),
            card_message_id: Some(1),
            created_at: 1,
            decided_by: None,
            decided_at: None,
        };
        let message = crate::tg::types::Message::from_raw(serde_json::json!({
            "text": "審核\n群組 Example Group -1001234567890\n對象 Alice 42\n訊息 77",
        }));
        let link = |case: &Case, keep| named_moderation_done(&message, case, keep).unwrap();
        assert!(link(&case, true).contains("https://t.me/c/1234567890/77"));
        assert!(link(&case, false).contains("https://web.telegram.org/k/#-1234567890"));
        case.action = "delete_mute".into();
        for state in ["open", "muted"] {
            case.state = state.into();
            let rendered = link(&case, true);
            assert!(rendered.contains("https://web.telegram.org/k/#-1234567890"));
            assert!(!rendered.contains("t.me/c/"));
        }
    }

    fn extract_placeholders(text: &str) -> BTreeMap<&str, usize> {
        let mut counts = BTreeMap::new();
        let mut rest = text;
        while let Some(start) = rest.find('{') {
            let after = &rest[start + 1..];
            if let Some(end) = after.find('}') {
                *counts.entry(&after[..end]).or_insert(0) += 1;
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
        counts
    }

    fn extract_html_tags(text: &str) -> BTreeMap<&str, usize> {
        let mut counts = BTreeMap::new();
        let mut rest = text;
        while let Some(start) = rest.find('<') {
            let after = &rest[start..];
            if let Some(end) = after.find('>') {
                *counts.entry(&after[..=end]).or_insert(0) += 1;
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
        counts
    }

    fn count_commands(text: &str) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for cmd in ["/kick", "/unban", "/help"] {
            let n = text.matches(cmd).count();
            if n > 0 {
                counts.insert(cmd, n);
            }
        }
        counts
    }

    fn extract_emojis(text: &str) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for emoji in [
            "🛡️", "🙃", "😼", "🎯", "🙈", "⌛", "👋", "⚠️", "✅", "🚫", "❎", "⏳", "🔨",
        ] {
            let n = text.matches(emoji).count();
            if n > 0 {
                counts.insert(emoji, n);
            }
        }
        counts
    }

    #[test]
    fn legacy_constants_match_zh_tw_catalog_byte_for_byte() {
        let zh = group(Locale::ZhTw);
        assert_eq!(BTN_VERIFY, zh.btn_verify);
        assert_eq!(BTN_VERIFY, "🛡️ 開始驗證");
        assert_eq!(ADMIN_ONLY, zh.admin_only);
        assert_eq!(ADMIN_ONLY, "只有管理員可以操作這個按鈕。");
        assert_eq!(KICK_NEED_REPLY, zh.kick_need_reply);
        assert_eq!(
            KICK_NEED_REPLY,
            "用法：回覆廣告訊息輸入 /kick，或輸入 /kick 再 @ 對方（可以從成員清單點選）。"
        );
        assert_eq!(KICK_SELF, zh.kick_self);
        assert_eq!(KICK_SELF, "不能擊落自己喔 🙃");
        assert_eq!(KICK_BOT_SELF, zh.kick_bot_self);
        assert_eq!(KICK_BOT_SELF, "想擊落我？沒那麼容易 😼");
        assert_eq!(KICK_TARGET_ADMIN, zh.kick_target_admin);
        assert_eq!(KICK_TARGET_ADMIN, "不能擊落管理員。");
        assert_eq!(KICK_UNKNOWN_TARGET, zh.kick_unknown_target);
        assert_eq!(KICK_UNKNOWN_TARGET, "無法辨識要擊落的對象。");
        assert_eq!(KICK_CHANNEL_ADMIN_ONLY, zh.kick_channel_admin_only);
        assert_eq!(KICK_CHANNEL_ADMIN_ONLY, "封鎖頻道身分只有管理員可以操作。");
        assert_eq!(KICK_NOT_MEMBER, zh.kick_not_member);
        assert_eq!(KICK_NOT_MEMBER, "你不是這個群組的成員，請先加入群組。");
        assert_eq!(KICK_FAILED, zh.kick_failed);
        assert_eq!(KICK_FAILED, "擊落失敗，請確認我有封鎖成員的權限。");
        assert_eq!(KICK_TARGET_UNKNOWN_TENURE, zh.kick_target_unknown_tenure);
        assert_eq!(
            KICK_TARGET_UNKNOWN_TENURE,
            "無法確認對方的入群時間（可能是我上線前就在群裡的成員），請管理員處理。"
        );
        assert_eq!(BTN_KICK_CONFIRM, zh.btn_kick_confirm);
        assert_eq!(BTN_KICK_CONFIRM, "🎯 是廣告，擊落！");
        assert_eq!(BTN_KICK_CANCEL, zh.btn_kick_cancel);
        assert_eq!(BTN_KICK_CANCEL, "🙈 手滑了");
        assert_eq!(KICK_NOT_YOURS, zh.kick_not_yours);
        assert_eq!(KICK_NOT_YOURS, "這不是你的操作。");
        assert_eq!(KICK_CANCELLED, zh.kick_cancelled);
        assert_eq!(KICK_CANCELLED, "已取消。");
        assert_eq!(KICK_STALE, zh.kick_stale);
        assert_eq!(KICK_STALE, "這個擊落請求已經處理過了。");
        assert_eq!(KICK_EXPIRED, zh.kick_expired);
        assert_eq!(KICK_EXPIRED, "⌛ 擊落確認已逾時，需要的話請重新使用 /kick。");
        assert_eq!(PERMISSION_DENIED, zh.permission_denied);
        assert_eq!(PERMISSION_DENIED, "權限不足，只有管理員可以使用這個指令。");
        assert_eq!(ENABLED, zh.enabled);
        assert_eq!(
            ENABLED,
            "🛡️ 入群驗證已啟用。\n新成員加入時會先禁言，完成真人驗證後自動解除。輸入 /help 查看指令。"
        );
        assert_eq!(NOT_ALLOWED_CHAT, zh.not_allowed_chat);
        assert_eq!(NOT_ALLOWED_CHAT, "這個機器人只服務特定群組，現在自動離開。");
        assert_eq!(HELP_GROUP, zh.help_group);
        for expected in ["永久封鎖", "48 小時", "30 天", "冷卻", "有封鎖權限", "手動關閉"] {
            assert!(HELP_GROUP.contains(expected), "{expected}");
        }
        assert_eq!(MOD_AUTO_BAN_NOTICE, zh.mod_auto_ban_notice);
        assert_eq!(MOD_AUTO_BAN_NOTICE, "已封鎖廣告來源。");
        assert_eq!(BTN_OPEN_APP, zh.btn_open_app);
        assert_eq!(BTN_OPEN_APP, "🛡️ 開始驗證");
        assert_eq!(LINK_INVALID, zh.link_invalid);
        assert_eq!(
            LINK_INVALID,
            "這個驗證連結已經失效了。如果你還沒進群，請重新加入群組再試一次。"
        );
        assert_eq!(LINK_NOT_YOURS, zh.link_not_yours);
        assert_eq!(LINK_NOT_YOURS, "這不是你的驗證連結喔，請點自己那則歡迎訊息裡的按鈕。");
        assert_eq!(ALREADY_PASSED, zh.already_passed);
        assert_eq!(ALREADY_PASSED, "你已經通過驗證了，可以回群組聊天囉！");
        assert_eq!(HELP_PRIVATE, zh.help_private);
        for expected in ["Cap", "瀏覽器", "30 天", "申訴", "斜線", "聯絡群組管理員", "私密審核群"] {
            assert!(HELP_PRIVATE.contains(expected), "{expected}");
        }
    }

    #[test]
    fn legacy_functions_match_zh_tw_byte_for_byte() {
        let user = mention(1000001, "alice");
        let admin = mention(1000002, "admin");

        assert_eq!(minutes(30), minutes_in(Locale::ZhTw, 30));
        assert_eq!(minutes(30), "30 秒");
        assert_eq!(minutes(600), minutes_in(Locale::ZhTw, 600));
        assert_eq!(minutes(600), "10 分鐘");
        assert_eq!(minutes(3600), minutes_in(Locale::ZhTw, 3600));
        assert_eq!(minutes(3600), "1 小時");
        assert_eq!(minutes(86_400), minutes_in(Locale::ZhTw, 86_400));
        assert_eq!(minutes(86_400), "1 天");

        assert_eq!(duration(3900), duration_in(Locale::ZhTw, 3900));
        assert_eq!(duration(3900), "1 小時 5 分");
        assert_eq!(duration(65), duration_in(Locale::ZhTw, 65));
        assert_eq!(duration(65), "1 分 5 秒");

        assert_eq!(join_prompt(&user, 600), join_prompt_in(Locale::ZhTw, &user, 600));
        assert_eq!(
            join_prompt(&user, 600),
            format!(
                "👋 歡迎 {user}！\n請在 <b>10 分鐘</b>內點下方按鈕完成真人驗證，驗證前暫時無法發言。\n逾時會被移出群組，7 天內再次逾時未開始驗證會被永久封鎖。"
            )
        );
        assert_eq!(
            private_verify("Example <Group>", 600),
            private_verify_in(Locale::ZhTw, "Example <Group>", 600)
        );
        assert_eq!(
            private_verify("Example <Group>", 600),
            "你正在加入「Example &lt;Group&gt;」。\n請在 <b>10 分鐘</b>內點下方按鈕完成真人驗證，整個過程只需要幾秒鐘。"
        );
        assert_eq!(
            private_verify("Example Group", 0),
            "你正在加入「Example Group」。\n請在 <b>1 秒</b>內點下方按鈕完成真人驗證，整個過程只需要幾秒鐘。"
        );
        assert_eq!(
            private_passed("Example <Group>"),
            private_passed_in(Locale::ZhTw, "Example <Group>")
        );
        assert_eq!(
            private_passed("Example <Group>"),
            "✅ 驗證成功！你現在可以在「Example &lt;Group&gt;」發言了。"
        );
        assert_eq!(
            private_failed("Example <Group>", 3600),
            private_failed_in(Locale::ZhTw, "Example <Group>", 3600)
        );
        assert_eq!(
            private_failed("Example <Group>", 3600),
            "🚫 你沒有通過「Example &lt;Group&gt;」的驗證，1 小時後才能重新加入。如果你是真人，請聯絡群組管理員。"
        );
        assert_eq!(join_prompt_review(&user), join_prompt_review_in(Locale::ZhTw, &user));
        assert_eq!(
            join_prompt_review(&user),
            format!("⚠️ {user} 的驗證需要管理員確認。\n管理員請用下方按鈕放行或移出。")
        );
        assert_eq!(passed_notice(&user), passed_notice_in(Locale::ZhTw, &user));
        assert_eq!(passed_notice(&user), format!("✅ {user} 已通過驗證，歡迎加入！"));
        assert_eq!(failed_notice(&user, 3600), failed_notice_in(Locale::ZhTw, &user, 3600));
        assert_eq!(
            failed_notice(&user, 3600),
            format!("🚫 {user} 未通過驗證，已移出群組（1 小時內無法再加入）。")
        );
        assert_eq!(
            expired_notice(&user, 3600),
            expired_notice_in(Locale::ZhTw, &user, 3600)
        );
        assert_eq!(
            expired_notice(&user, 3600),
            format!("⌛ {user} 驗證逾時，已移出群組（1 小時內無法再加入）。")
        );
        assert_eq!(
            admin_passed_notice(&admin, &user),
            admin_passed_notice_in(Locale::ZhTw, &admin, &user)
        );
        assert_eq!(
            admin_passed_notice(&admin, &user),
            format!("✅ {admin} 已放行 {user}。")
        );
        assert_eq!(
            admin_kicked_notice(&admin, &user),
            admin_kicked_notice_in(Locale::ZhTw, &admin, &user)
        );
        assert_eq!(
            admin_kicked_notice(&admin, &user),
            format!("❎ {admin} 已將 {user} 移出群組並永久封鎖。")
        );
        assert_eq!(lift_failed(&user), lift_failed_in(Locale::ZhTw, &user));
        assert_eq!(
            lift_failed(&user),
            format!("⚠️ {user} 已通過驗證，但我無法解除禁言，請管理員手動解除。")
        );
        assert_eq!(kick_need_days(30, 5), kick_need_days_in(Locale::ZhTw, 30, 5));
        assert_eq!(
            kick_need_days(30, 5),
            "群友需要入群滿 <b>30</b> 天才能使用 /kick（你目前入群 5 天）。"
        );
        assert_eq!(
            kick_target_too_old(&user, 45, 30),
            kick_target_too_old_in(Locale::ZhTw, &user, 45, 30)
        );
        assert_eq!(
            kick_target_too_old(&user, 45, 30),
            format!("{user} 已入群 45 天（超過 30 天），群友無法擊落，請管理員處理。")
        );
        assert_eq!(kick_cooldown(3900), kick_cooldown_in(Locale::ZhTw, 3900));
        assert_eq!(
            kick_cooldown(3900),
            "⏳ 冷卻中，還要等 1 小時 5 分。\n看到廣告可以請其他群友幫忙擊落。"
        );
        assert_eq!(kick_confirm(&user), kick_confirm_in(Locale::ZhTw, &user));
        assert_eq!(
            kick_confirm(&user),
            format!("確定要擊落 {user} 嗎？\n\n<b>這個功能只能用來處理廣告帳號，請勿意氣用事。</b>")
        );
        assert_eq!(
            kick_done(&admin, &user, 0),
            kick_done_in(Locale::ZhTw, &admin, &user, 0)
        );
        assert_eq!(kick_done(&admin, &user, 0), format!("🎯 {admin} 已擊落 {user}。"));
        assert_eq!(
            kick_done(&admin, &user, 3),
            kick_done_in(Locale::ZhTw, &admin, &user, 3)
        );
        assert_eq!(
            kick_done(&admin, &user, 3),
            format!("🎯 {admin} 已擊落 {user}，並清除 3 則訊息。")
        );
        assert_eq!(
            kick_partial(&admin, &user),
            kick_partial_in(Locale::ZhTw, &admin, &user)
        );
        assert_eq!(
            kick_partial(&admin, &user),
            format!("{admin} 已刪除廣告訊息，但封鎖 {user} 失敗。")
        );
        assert_eq!(admin_ban_done(&user, 0), admin_ban_done_in(Locale::ZhTw, &user, 0));
        assert_eq!(admin_ban_done(&user, 0), format!("🔨 已封鎖 {user}。"));
        assert_eq!(admin_ban_done(&user, 2), admin_ban_done_in(Locale::ZhTw, &user, 2));
        assert_eq!(admin_ban_done(&user, 2), format!("🔨 已封鎖 {user}，並清除 2 則訊息。"));
        assert_eq!(
            channel_banned("Example <Group>"),
            channel_banned_in(Locale::ZhTw, "Example <Group>")
        );
        assert_eq!(
            channel_banned("Example <Group>"),
            "🔨 已封鎖頻道「Example &lt;Group&gt;」。"
        );
    }

    fn assert_balanced_bold_tags(text: &str, context: &str) {
        let mut depth = 0usize;
        let mut rest = text;
        while let Some(start) = rest.find('<') {
            let after = &rest[start..];
            let end = after
                .find('>')
                .unwrap_or_else(|| panic!("unclosed '<' in {context}: {text}"));
            match &after[..=end] {
                "<b>" => depth += 1,
                "</b>" => {
                    assert!(depth > 0, "unexpected </b> in {context}: {text}");
                    depth -= 1;
                }
                _ => {}
            }
            rest = &after[end + 1..];
        }
        assert_eq!(depth, 0, "unclosed <b> in {context}: {text}");
    }

    #[test]
    fn join_prompt_for_renders_single_and_two_section_prompts() {
        let user = mention(1000001, "alice");

        // Same locale -> single section (no blank line separator), identical to join_prompt_in.
        for locale in ALL {
            let single = join_prompt_for(locale, locale, &user, 600);
            assert_eq!(single, join_prompt_in(locale, &user, 600));
            assert!(
                !single.contains("\n\n"),
                "same-locale prompt had blank line for {locale}"
            );
            assert_balanced_bold_tags(&single, &format!("single {locale}"));
        }
        assert_eq!(
            join_prompt_for(Locale::ZhTw, Locale::ZhTw, &user, 600),
            join_prompt(&user, 600)
        );
        assert_eq!(
            join_prompt_for(Locale::En, Locale::En, &user, 600),
            join_prompt_in(Locale::En, &user, 600)
        );

        // Cross-locale -> two sections separated by "\n\n", section 2 omits mention and uses member timeout format.
        let pairs = [
            (Locale::ZhTw, Locale::Ja, "10 分鐘", "10分"),
            (Locale::ZhTw, Locale::Ru, "10 分鐘", "10 минут"),
            (Locale::ZhTw, Locale::En, "10 分鐘", "10 minutes"),
            (Locale::ZhTw, Locale::ZhCn, "10 分鐘", "10 分钟"),
            (Locale::En, Locale::Ja, "10 minutes", "10分"),
        ];
        for (group_locale, member_locale, group_timeout, member_timeout) in pairs {
            let rendered = join_prompt_for(group_locale, member_locale, &user, 600);
            let sections: Vec<&str> = rendered.split("\n\n").collect();
            assert_eq!(
                sections.len(),
                2,
                "expected 2 sections for {group_locale}/{member_locale}"
            );
            assert_eq!(sections[0], join_prompt_in(group_locale, &user, 600));
            assert_eq!(sections[1], join_prompt_extra_in(member_locale, 600));
            assert!(sections[0].contains(&user));
            assert!(sections[0].contains(&format!("<b>{group_timeout}</b>")));
            assert!(!sections[1].contains(&user));
            assert!(!sections[1].contains("alice"));
            assert!(sections[1].contains(&format!("<b>{member_timeout}</b>")));
            assert_balanced_bold_tags(&rendered, &format!("{group_locale}/{member_locale}"));
        }

        // All 20 distinct locale pairs produce valid two-section prompts.
        for group_locale in ALL {
            for member_locale in ALL {
                if group_locale == member_locale {
                    continue;
                }
                let rendered = join_prompt_for(group_locale, member_locale, &user, 300);
                assert_eq!(
                    rendered,
                    format!(
                        "{}\n\n{}",
                        join_prompt_in(group_locale, &user, 300),
                        join_prompt_extra_in(member_locale, 300)
                    )
                );
                assert_balanced_bold_tags(&rendered, &format!("{group_locale}/{member_locale}"));
            }
        }
    }

    #[test]
    fn japanese_catalog_follows_terminology_rules() {
        let ja = group(Locale::Ja);
        for (name, val) in ja.entries() {
            assert!(
                !val.contains("本人認証"),
                "ja field {name} must use 認証 instead of 本人認証: {val}"
            );
        }
        for (name, val) in [
            ("join_prompt", ja.join_prompt),
            ("join_prompt_extra", ja.join_prompt_extra),
        ] {
            assert!(val.contains("認証"), "ja field {name} missing 認証");
            assert!(
                val.contains("グループから削除"),
                "ja field {name} missing グループから削除"
            );
            assert!(!val.contains("退出"), "ja field {name} must not use 退出");
        }
    }

    #[test]
    fn btn_verify_for_handles_single_and_bilingual_labels_for_all_pairs() {
        assert_eq!(btn_verify_label(Locale::ZhTw), "開始驗證");
        assert_eq!(btn_verify_label(Locale::ZhCn), "开始验证");
        assert_eq!(btn_verify_label(Locale::En), "Start verification");
        assert_eq!(btn_verify_label(Locale::Ja), "認証を始める");
        assert_eq!(btn_verify_label(Locale::Ru), "Начать проверку");

        assert_eq!(btn_verify_for(Locale::ZhTw, Locale::Ja), "🛡️ 開始驗證 / 認証を始める");
        assert_eq!(btn_verify_for(Locale::ZhTw, Locale::ZhTw), BTN_VERIFY);

        for group_locale in ALL {
            let label = btn_verify_label(group_locale);
            assert!(!label.contains("🛡️"));
            assert_eq!(group(group_locale).btn_verify, format!("🛡️ {label}"));

            for member_locale in ALL {
                let button = btn_verify_for(group_locale, member_locale);
                if group_locale == member_locale {
                    assert_eq!(button, group(group_locale).btn_verify);
                    assert_eq!(button.matches("🛡️").count(), 1);
                    assert!(!button.contains(" / "));
                } else {
                    assert_eq!(
                        button,
                        format!(
                            "{} / {}",
                            group(group_locale).btn_verify,
                            btn_verify_label(member_locale)
                        )
                    );
                    assert_eq!(button.matches("🛡️").count(), 1);
                }
            }
        }
    }

    #[test]
    fn private_reply_strings_render_and_escape_across_all_locales() {
        for locale in ALL {
            let catalog = group(locale);
            assert!(!catalog.btn_open_app.is_empty());
            assert!(!catalog.link_invalid.is_empty());
            assert!(!catalog.link_not_yours.is_empty());
            assert!(!catalog.already_passed.is_empty());
            for text in [catalog.help_group, catalog.help_private] {
                super::assert_help_markdown(text);
                assert!(text.contains("30") && text.contains("48"), "{locale}");
                for command in ["/kick", "/unban", "/raid status", "/raid on", "/raid off", "/help"] {
                    assert!(text.contains(&format!("`{command}`")), "{locale} missing {command}");
                }
            }
            assert!(catalog.help_private.contains("Cap") && catalog.help_private.contains("Google"));
            let (_, common) = catalog.help_group.split_once("\n\n").unwrap();
            let (table, advanced) = common.split_once("\n\n").unwrap();
            assert!(catalog.help_private.contains(table) && catalog.help_private.contains(advanced));
            for command in ["/teachall", "/teachstatus"] {
                assert!(!catalog.help_group.contains(command));
                assert!(catalog.help_private.contains(&format!("`{command}`")));
            }

            let verify = private_verify_in(locale, "Example <Group> & {timeout}", 0);
            assert!(verify.contains("Example &lt;Group&gt; &amp; {timeout}"));
            assert!(verify.contains(&format!("<b>{}</b>", minutes_in(locale, 1))));
            assert_balanced_bold_tags(&verify, &format!("private_verify {locale}"));

            let passed = private_passed_in(locale, "Example <Group>");
            assert!(passed.contains("Example &lt;Group&gt;"));

            let failed = private_failed_in(locale, "Example <Group> & {ban_duration}", 3600);
            assert!(failed.contains("Example &lt;Group&gt; &amp; {ban_duration}"));
            assert!(failed.contains(&minutes_in(locale, 3600)));
        }
    }

    #[test]
    fn all_locales_have_complete_parity_with_zh_tw() {
        let base = group(Locale::ZhTw).entries();
        for locale in ALL {
            let entries = group(locale).entries();
            assert_eq!(entries.len(), base.len());
            for ((base_name, base_val), (name, val)) in base.iter().zip(entries.iter()) {
                assert_eq!(base_name, name);
                assert!(!val.trim().is_empty(), "locale {locale} has empty field {name}");
                assert_eq!(
                    extract_placeholders(val),
                    extract_placeholders(base_val),
                    "locale {locale} field {name} placeholder mismatch"
                );
                assert_eq!(
                    extract_html_tags(val),
                    extract_html_tags(base_val),
                    "locale {locale} field {name} HTML tag mismatch"
                );
                assert_eq!(
                    count_commands(val),
                    count_commands(base_val),
                    "locale {locale} field {name} command mismatch"
                );
                assert_eq!(
                    val.matches('\n').count(),
                    base_val.matches('\n').count(),
                    "locale {locale} field {name} newline count mismatch"
                );
                assert_eq!(
                    extract_emojis(val),
                    extract_emojis(base_val),
                    "locale {locale} field {name} emoji mismatch"
                );
                assert_balanced_bold_tags(val, &format!("{locale}.{name}"));
            }
        }
    }

    #[test]
    fn raid_and_second_strike_notices_follow_the_group_language() {
        let user = mention(1000001, "alice");
        let en = group(Locale::En).raid_notice;
        assert_eq!(raid_notice_in(Locale::En), en);
        for locale in [Locale::ZhTw, Locale::ZhCn, Locale::Ja, Locale::Ru] {
            assert_eq!(
                raid_notice_in(locale),
                format!(
                    "{}
{en}",
                    group(locale).raid_notice
                ),
                "{locale}"
            );
            assert!(second_strike_notice_in(locale, &user).contains(&user), "{locale}");
        }
        assert_eq!(
            raid_notice(),
            format!(
                "🚨 偵測到大量帳號同時加入，入群驗證暫停中。新加入的成員會先被移出，請過幾分鐘再重新加入。
{en}"
            )
        );
        assert_eq!(
            second_strike_notice(&user),
            format!("⌛ {user} 再次逾時未開始驗證，已移出群組並永久封鎖。")
        );
        assert!(second_strike_notice_in(Locale::Ja, &user).contains("永久BAN"));
    }

    #[test]
    fn admin_kicked_notice_uses_permanent_ban_wording_in_every_locale() {
        let admin = mention(1000002, "admin");
        let user = mention(1000001, "alice");
        assert_eq!(
            admin_kicked_notice_in(Locale::ZhTw, &admin, &user),
            format!("❎ {admin} 已將 {user} 移出群組並永久封鎖。")
        );
        assert!(admin_kicked_notice_in(Locale::ZhCn, &admin, &user).contains("永久封禁"));
        assert!(admin_kicked_notice_in(Locale::En, &admin, &user).contains("banned them permanently"));
        assert!(admin_kicked_notice_in(Locale::Ja, &admin, &user).contains("永久BAN"));
        assert!(admin_kicked_notice_in(Locale::Ru, &admin, &user).contains("навсегда заблокировал"));
    }

    #[test]
    fn template_rendering_does_not_reexpand_substituted_values() {
        let evil_user = "<a href=\"tg://user?id=1000001\">{timeout}</a>";
        for locale in ALL {
            let rendered = join_prompt_in(locale, evil_user, 600);
            assert!(
                rendered.contains("{timeout}"),
                "locale {locale} re-expanded placeholder inside user mention: {rendered}"
            );
            let channel = channel_banned_in(locale, "<script>&\"test\"");
            assert!(channel.contains("&lt;script&gt;&amp;&quot;test&quot;"));
        }
    }

    #[test]
    fn minutes_in_formats_all_five_locales_and_plurals() {
        assert_eq!(minutes_in(Locale::ZhTw, 30), "30 秒");
        assert_eq!(minutes_in(Locale::ZhTw, 600), "10 分鐘");
        assert_eq!(minutes_in(Locale::ZhTw, 3600), "1 小時");
        assert_eq!(minutes_in(Locale::ZhTw, 86_400), "1 天");

        assert_eq!(minutes_in(Locale::ZhCn, 30), "30 秒");
        assert_eq!(minutes_in(Locale::ZhCn, 600), "10 分钟");
        assert_eq!(minutes_in(Locale::ZhCn, 3600), "1 小时");
        assert_eq!(minutes_in(Locale::ZhCn, 86_400), "1 天");

        assert_eq!(minutes_in(Locale::En, 0), "0 seconds");
        assert_eq!(minutes_in(Locale::En, 1), "1 second");
        assert_eq!(minutes_in(Locale::En, 30), "30 seconds");
        assert_eq!(minutes_in(Locale::En, 60), "1 minute");
        assert_eq!(minutes_in(Locale::En, 600), "10 minutes");
        assert_eq!(minutes_in(Locale::En, 3600), "1 hour");
        assert_eq!(minutes_in(Locale::En, 7200), "2 hours");
        assert_eq!(minutes_in(Locale::En, 86_400), "1 day");
        assert_eq!(minutes_in(Locale::En, 172_800), "2 days");

        assert_eq!(minutes_in(Locale::Ja, 30), "30秒");
        assert_eq!(minutes_in(Locale::Ja, 600), "10分");
        assert_eq!(minutes_in(Locale::Ja, 3600), "1時間");
        assert_eq!(minutes_in(Locale::Ja, 86_400), "1日");

        // Russian Slavic plurals: 1, 2, 5, 11, 21, 22 across all four units
        assert_eq!(minutes_in(Locale::Ru, 1), "1 секунда");
        assert_eq!(minutes_in(Locale::Ru, 2), "2 секунды");
        assert_eq!(minutes_in(Locale::Ru, 5), "5 секунд");
        assert_eq!(minutes_in(Locale::Ru, 11), "11 секунд");
        assert_eq!(minutes_in(Locale::Ru, 21), "21 секунда");
        assert_eq!(minutes_in(Locale::Ru, 22), "22 секунды");

        assert_eq!(minutes_in(Locale::Ru, 60), "1 минута");
        assert_eq!(minutes_in(Locale::Ru, 2 * 60), "2 минуты");
        assert_eq!(minutes_in(Locale::Ru, 5 * 60), "5 минут");
        assert_eq!(minutes_in(Locale::Ru, 11 * 60), "11 минут");
        assert_eq!(minutes_in(Locale::Ru, 21 * 60), "21 минута");
        assert_eq!(minutes_in(Locale::Ru, 22 * 60), "22 минуты");

        assert_eq!(minutes_in(Locale::Ru, 3600), "1 час");
        assert_eq!(minutes_in(Locale::Ru, 2 * 3600), "2 часа");
        assert_eq!(minutes_in(Locale::Ru, 5 * 3600), "5 часов");
        assert_eq!(minutes_in(Locale::Ru, 11 * 3600), "11 часов");
        assert_eq!(minutes_in(Locale::Ru, 21 * 3600), "21 час");
        assert_eq!(minutes_in(Locale::Ru, 22 * 3600), "22 часа");

        assert_eq!(minutes_in(Locale::Ru, 86_400), "1 день");
        assert_eq!(minutes_in(Locale::Ru, 2 * 86_400), "2 дня");
        assert_eq!(minutes_in(Locale::Ru, 5 * 86_400), "5 дней");
        assert_eq!(minutes_in(Locale::Ru, 11 * 86_400), "11 дней");
        assert_eq!(minutes_in(Locale::Ru, 21 * 86_400), "21 день");
        assert_eq!(minutes_in(Locale::Ru, 22 * 86_400), "22 дня");
    }

    #[test]
    fn duration_in_formats_all_five_locales_and_composites() {
        // Negative clamps to 0
        assert_eq!(duration_in(Locale::ZhTw, -5), "0 秒");
        assert_eq!(duration_in(Locale::En, -5), "0 seconds");
        assert_eq!(duration_in(Locale::Ru, -5), "0 секунд");

        // All 5 branches for each locale
        assert_eq!(duration_in(Locale::ZhTw, 30), "30 秒");
        assert_eq!(duration_in(Locale::ZhTw, 600), "10 分鐘");
        assert_eq!(duration_in(Locale::ZhTw, 125), "2 分 5 秒");
        assert_eq!(duration_in(Locale::ZhTw, 3600), "1 小時");
        assert_eq!(duration_in(Locale::ZhTw, 3900), "1 小時 5 分");

        assert_eq!(duration_in(Locale::ZhCn, 30), "30 秒");
        assert_eq!(duration_in(Locale::ZhCn, 600), "10 分钟");
        assert_eq!(duration_in(Locale::ZhCn, 125), "2 分 5 秒");
        assert_eq!(duration_in(Locale::ZhCn, 3600), "1 小时");
        assert_eq!(duration_in(Locale::ZhCn, 3900), "1 小时 5 分");

        assert_eq!(duration_in(Locale::En, 1), "1 second");
        assert_eq!(duration_in(Locale::En, 30), "30 seconds");
        assert_eq!(duration_in(Locale::En, 60), "1 minute");
        assert_eq!(duration_in(Locale::En, 600), "10 minutes");
        assert_eq!(duration_in(Locale::En, 125), "2 min 5 sec");
        assert_eq!(duration_in(Locale::En, 3600), "1 hour");
        assert_eq!(duration_in(Locale::En, 7200), "2 hours");
        assert_eq!(duration_in(Locale::En, 3900), "1 hour 5 min");
        assert_eq!(duration_in(Locale::En, 7500), "2 hours 5 min");

        assert_eq!(duration_in(Locale::Ja, 30), "30秒");
        assert_eq!(duration_in(Locale::Ja, 600), "10分");
        assert_eq!(duration_in(Locale::Ja, 125), "2分5秒");
        assert_eq!(duration_in(Locale::Ja, 3600), "1時間");
        assert_eq!(duration_in(Locale::Ja, 3900), "1時間5分");

        assert_eq!(duration_in(Locale::Ru, 1), "1 секунда");
        assert_eq!(duration_in(Locale::Ru, 2), "2 секунды");
        assert_eq!(duration_in(Locale::Ru, 5), "5 секунд");
        assert_eq!(duration_in(Locale::Ru, 11), "11 секунд");
        assert_eq!(duration_in(Locale::Ru, 21), "21 секунда");
        assert_eq!(duration_in(Locale::Ru, 22), "22 секунды");
        assert_eq!(duration_in(Locale::Ru, 60), "1 минута");
        assert_eq!(duration_in(Locale::Ru, 120), "2 минуты");
        assert_eq!(duration_in(Locale::Ru, 300), "5 минут");
        assert_eq!(duration_in(Locale::Ru, 660), "11 минут");
        assert_eq!(duration_in(Locale::Ru, 1260), "21 минута");
        assert_eq!(duration_in(Locale::Ru, 1320), "22 минуты");
        assert_eq!(duration_in(Locale::Ru, 61), "1 минута 1 секунда");
        assert_eq!(duration_in(Locale::Ru, 125), "2 минуты 5 секунд");
        assert_eq!(duration_in(Locale::Ru, 3600), "1 час");
        assert_eq!(duration_in(Locale::Ru, 7200), "2 часа");
        assert_eq!(duration_in(Locale::Ru, 18_000), "5 часов");
        assert_eq!(duration_in(Locale::Ru, 39_600), "11 часов");
        assert_eq!(duration_in(Locale::Ru, 75_600), "21 час");
        assert_eq!(duration_in(Locale::Ru, 79_200), "22 часа");
        assert_eq!(duration_in(Locale::Ru, 3900), "1 час 5 минут");
        assert_eq!(duration_in(Locale::Ru, 7260), "2 часа 1 минута");
    }

    #[test]
    fn template_plurals_work_for_days_and_deleted_messages() {
        let actor = mention(1000002, "admin");
        let target = mention(1000001, "alice");

        assert!(kick_need_days_in(Locale::En, 1, 0).contains("<b>1</b> day"));
        assert!(kick_need_days_in(Locale::En, 1, 1).contains("1 day)"));
        assert!(kick_need_days_in(Locale::En, 30, 5).contains("<b>30</b> days"));
        assert!(kick_need_days_in(Locale::En, 30, 5).contains("5 days)"));

        assert!(kick_need_days_in(Locale::Ru, 1, 1).contains("<b>1</b> день"));
        assert!(kick_need_days_in(Locale::Ru, 2, 2).contains("<b>2</b> дня"));
        assert!(kick_need_days_in(Locale::Ru, 5, 11).contains("<b>5</b> дней"));
        assert!(kick_need_days_in(Locale::Ru, 21, 22).contains("<b>21</b> день"));
        assert!(kick_need_days_in(Locale::Ru, 21, 22).contains("22 дня"));

        assert!(kick_done_in(Locale::En, &actor, &target, 0).ends_with(&format!("{target}.")));
        assert!(kick_done_in(Locale::En, &actor, &target, 1).contains("1 message."));
        assert!(kick_done_in(Locale::En, &actor, &target, 2).contains("2 messages."));

        assert!(admin_ban_done_in(Locale::Ru, &target, 1).contains("удалено 1 сообщение."));
        assert!(admin_ban_done_in(Locale::Ru, &target, 2).contains("удалено 2 сообщения."));
        assert!(admin_ban_done_in(Locale::Ru, &target, 5).contains("удалено 5 сообщений."));
        assert!(admin_ban_done_in(Locale::Ru, &target, 11).contains("удалено 11 сообщений."));
        assert!(admin_ban_done_in(Locale::Ru, &target, 21).contains("удалено 21 сообщение."));
        assert!(admin_ban_done_in(Locale::Ru, &target, 22).contains("удалено 22 сообщения."));
    }

    #[test]
    fn profile_decision_notice_keeps_unavailable_material_numbers_distinct_from_system_rules() {
        let identity = CardIdentity::new(-100111, "Example Group", 42, "Alice");
        for rotated in [false, true] {
            let source = ProfileBanSource::Shared {
                material: None,
                rotated,
            };
            let text = profile_decision_notice(&identity, true, source);
            assert!(text.contains("共用素材（編號暫時無法查詢）"));
            assert!(!text.contains("GATE_BIO_DENYLIST"));
            assert_eq!(text.contains("Gemini"), rotated);
            assert!(text.contains("/unban -100111 42"));
        }
    }

    #[test]
    fn emoji_progress_shows_known_sources_and_fits_the_remaining_utf16_budget() {
        let counts = crate::join_rules::EmojiProgress {
            accounts: 4,
            days: 2,
            baseline: 19,
            trusted: 3,
            mature: 27,
        };
        let progress = [Some(counts), None];
        let mut text = String::new();
        assert!(append_emoji_progress(&mut text, 640, -100111, 7, progress, None, None));
        assert!(!text.contains("補查"));
        assert!(text.contains("組合前，達標不代表啟用"));
        assert!(text.contains("近 7 天"));
        assert!(text.contains("近 30 天正常發言者"));
        assert!(text.contains("資格可重疊"));
        assert!(text.contains("現行門檻為一般 20、成熟通過 30 人。影子觀察仍需 72 小時，新命中 10 個不同帳號。"));
        assert!(!text.contains("歷史回算"));
        assert!(text.contains("姓名序列 移出 4/5 人、2/2 天，一般 19/20、可信任 3/5、通過 27/30"));
        assert!(!text.contains("表情狀態"));
        let first = text.clone();
        let second = [None, Some(counts)];
        assert!(append_emoji_progress(&mut text, 640, -100222, 7, second, None, None));
        assert!(text.contains("表情狀態"));
        assert_eq!(text.matches("組合前").count(), 1);
        let units = text.encode_utf16().count();
        assert!(units > text.chars().count());
        let mut limited = first.clone();
        assert!(!append_emoji_progress(
            &mut limited,
            units - 1,
            -100222,
            7,
            second,
            None,
            None
        ));
        assert_eq!(limited, first);
        assert!(append_emoji_progress(
            &mut limited,
            units,
            -100222,
            7,
            second,
            None,
            None
        ));
        assert_eq!(limited, text);
    }

    #[test]
    fn control_coverage_is_separate_from_qualification_and_fits_four_groups() {
        let coverage = crate::db::control_coverage::ControlCoverage {
            checked: 123,
            absent: 100,
            unknown: 20,
            classified: 87,
        };
        let mut only = String::new();
        assert!(append_emoji_progress(
            &mut only,
            1280,
            -100111,
            14,
            [None, None],
            Some(coverage),
            None
        ));
        assert!(only.contains("近 30 天補查 123 人（非門檻人數），確無狀態 100、狀態未知 20、頭貼分類 87"));
        assert!(!only.contains("移出 0/5"));

        let weight = crate::avatar_weights::Weight {
            removed: 123,
            released: 456,
            regular: 789,
            points: 100,
            ..Default::default()
        };
        let progress = crate::join_rules::EmojiProgress {
            accounts: 123,
            days: 14,
            baseline: 456,
            trusted: 789,
            mature: 987,
        };
        let chats = [-1001234567890, -1001234567891, -1002345678901, -1003456789012];
        let mut avatars = String::new();
        let mut emojis = String::new();
        for chat in chats {
            assert!(append_avatar_summary(&mut avatars, 1280, chat, weight, weight));
        }
        let limit = 1280 - avatars.encode_utf16().count();
        for chat in chats {
            assert!(append_emoji_progress(
                &mut emojis,
                limit,
                chat,
                14,
                [Some(progress); 2],
                Some(coverage),
                None
            ));
        }
        assert_eq!(emojis.matches("補查").count(), 4);
        assert_eq!(emojis.matches("移出 123/5").count(), 8);
        let before = emojis.clone();
        assert!(!append_emoji_progress(
            &mut emojis,
            before.encode_utf16().count() + 1,
            -100111,
            14,
            [None, None],
            Some(coverage),
            None
        ));
        assert_eq!(before, emojis);

        let activity = crate::join_rules::ChatActivity {
            speakers: 1234,
            passers: 2345,
            target: crate::join_rules::ControlFloors {
                baseline: 12,
                mature: 18,
            },
            enforced: Default::default(),
            hours: 71,
            history_since: None,
        };
        let original = "📋".repeat(1200);
        let remaining = 4096 - original.encode_utf16().count() - avatars.encode_utf16().count();
        emojis.clear();
        for chat in chats {
            assert!(append_emoji_progress(
                &mut emojis,
                remaining,
                chat,
                14,
                [Some(progress); 2],
                Some(coverage),
                Some(activity)
            ));
        }
        assert_eq!(
            emojis
                .matches("近 30 天發言 1234 人、通過滿一天 2345 人（篩除風險前）")
                .count(),
            4
        );
        assert_eq!(emojis.matches("連續觀測 71/72 小時，滿 72 小時才採用目標").count(), 4);
        assert_eq!(emojis.matches("自動封鎖目前仍需一般 20、成熟通過 30 人").count(), 4);
        assert_eq!(emojis.matches("目標影子新命中 6 個不同帳號").count(), 4);
        assert_eq!(emojis.matches("影子觀察仍需 72 小時，新命中 10 個不同帳號").count(), 4);
        assert!(!emojis.contains("歷史回算"));
        assert_eq!(emojis.matches("一般 456/12、可信任 789/5、通過 987/18").count(), 8);
        assert_eq!(emojis.matches("補查").count(), 4);
        assert!(emojis.encode_utf16().count() <= remaining);
        emojis.clear();
        for chat in chats {
            assert!(append_emoji_progress(
                &mut emojis,
                remaining,
                chat,
                14,
                [Some(progress); 2],
                Some(coverage),
                Some(crate::join_rules::ChatActivity {
                    history_since: Some(1),
                    ..activity
                }),
            ));
        }
        assert_eq!(emojis.matches("歷史回算（實測 71 小時）").count(), 4);
        assert_eq!(emojis.matches("影子至少 72 小時，新命中 6 個不同帳號").count(), 4);
        assert_eq!(emojis.matches("既有規則暫維持一般 20、成熟 30、影子 10").count(), 4);
        assert_eq!(emojis.matches("補查").count(), 4);
        assert!((original + &avatars + &emojis).encode_utf16().count() <= 4096);
    }

    #[test]
    fn current_emoji_thresholds_and_activation_show_the_effective_floor() {
        use crate::join_rules::{ChatActivity, ControlFloors};
        let floors = ControlFloors {
            baseline: 12,
            mature: 18,
        };
        let activity = ChatActivity {
            speakers: 68,
            passers: 47,
            target: floors,
            enforced: floors,
            hours: 72,
            history_since: None,
        };
        let mut text = String::new();
        assert!(append_emoji_progress(
            &mut text,
            640,
            -100111,
            7,
            [None, None],
            None,
            Some(activity)
        ));
        assert!(text.contains("現行門檻為一般 12、成熟通過 18 人"));
        assert!(text.contains("影子觀察仍需 72 小時，新命中 6 個不同帳號。"));
        assert!(!text.contains("歷史回算") && !text.contains("連續觀測"));
        let notice = join_rule_activated(7, "同一圖案", 12, 8, 23, floors);
        assert!(notice.contains("影子期間新命中 12/6 個不同帳號"));
        assert!(notice.contains("通過驗證滿 24 小時、無風險旗標且特徵已知 23/18 人"));
        assert!(notice.contains("所有對照命中 0"));
        assert!(notice.contains("驗證前直接被永久封鎖"));
        let ordinary = join_rule_activated(8, "共用大頭貼", 12, 8, 31, ControlFloors::default());
        assert!(ordinary.contains("影子期間新命中 12/10 個不同帳號"));
        assert!(ordinary.contains("特徵已知 31/30 人"));
    }

    #[test]
    fn historical_activity_never_substitutes_for_new_shadow_hits_or_elapsed_hours() {
        use crate::join_rules::{ChatActivity, ControlFloors};
        let floors = ControlFloors {
            baseline: 10,
            mature: 8,
        };
        let activity = ChatActivity {
            speakers: 20,
            passers: 30,
            target: floors,
            enforced: Default::default(),
            hours: 4,
            history_since: Some(1),
        };
        let mut text = String::new();
        assert!(append_emoji_progress(
            &mut text,
            640,
            -100111,
            7,
            [None, None],
            None,
            Some(activity)
        ));
        assert!(text.contains("歷史回算（實測 4 小時），提案達標即可開始影子觀察。"));
        assert!(text.contains("目標一般 10、成熟通過 8 人，影子至少 72 小時，新命中 3 個不同帳號。"));
        assert!(text.contains("實測與影子同步計時，啟用前依實測複核。既有規則暫維持一般 20、成熟 30、影子 10。"));
        assert!(!text.contains("已生效") && !text.contains("才採用目標") && !text.contains("72/72"));
    }

    #[test]
    fn avatar_summary_keeps_whole_groups_and_card_hints_stay_short() {
        use crate::avatar_model::Style;
        use crate::avatar_weights::Weight;
        let anime = Weight {
            removed: 7,
            released: 2,
            regular: 1,
            points: 76,
            ..Weight::default()
        };
        let real = Weight {
            removed: 3,
            released: 4,
            regular: 3,
            points: -76,
            ..Weight::default()
        };
        let mut summary = String::new();
        assert!(!append_avatar_summary(&mut summary, 20, -100111, anime, real));
        assert!(summary.is_empty());
        assert!(append_avatar_summary(&mut summary, 640, -100111, anime, real));
        assert!(summary.contains("動漫 7/2/1，權重 +76"));
        assert!(summary.contains("非動漫 3/4/3，權重 -76"));
        let first = summary.clone();
        assert!(!append_avatar_summary(
            &mut summary,
            first.encode_utf16().count() + 1,
            -100222,
            anime,
            real
        ));
        assert_eq!(summary, first);
        assert!(append_avatar_summary(&mut summary, 640, -100222, anime, real));
        assert_eq!(summary.matches("近 30 天").count(), 1);
        for (style, w, points) in [
            (Style::Anime, anime, "+76"),
            (Style::Real, real, "-76"),
            (Style::Real, Weight::default(), "0"),
        ] {
            let hint = avatar_hint(style, w);
            assert!(hint.contains("頭貼") && hint.ends_with(points));
            assert!(!hint.contains(['<', '>', '\n']));
            assert!(hint.encode_utf16().count() <= 40);
        }
    }

    #[test]
    fn learner_digest_reports_unstarted_timeout_summary_and_chat_breakdown() {
        let chat = -1001234567890;
        let mut counts = Counts::default();
        counts.chats.insert(chat, (1, 2, 0));
        counts.verification.known = 4;
        counts.verification.hits = 3;
        counts.verification.chats.insert(chat, 3);
        counts.unstarted_timeout.known = 6;
        counts.unstarted_timeout.hits = 5;
        counts.unstarted_timeout.days = 2;
        counts.unstarted_timeout.lift = 8.25;
        counts.unstarted_timeout.chats.insert(chat, 5);
        let mut proposal = Proposal {
            candidate: Candidate {
                rule: Conjunction::parse("premium+bio_destination").unwrap(),
                counts,
            },
            rationale: String::new(),
        };
        let metrics = Metrics {
            positives: 0,
            negatives: 0,
            hits: 0,
            shadow_rules: 0,
        };
        let summary = format!(
            "\n\n近 30 天證據群組：管理員移出 {} 人、反覆驗證失敗 {} 人、逾時未開始驗證 {} 人、突襲加入 {} 人。",
            1, 4, 6, 0
        );
        let unstarted = format!(
            "\n逾時未開始驗證帳號的特徵命中 {}/{} 人｜{} 天｜相對一般組 {:.2} 倍",
            5, 6, 2, 8.25
        );

        let text = learner_digest(
            "",
            &[],
            std::slice::from_ref(&proposal),
            &metrics,
            [1, 4, 6, 0],
            [1, 2, 3],
            [4, 5],
        );
        let (body, footer) = text.split_once(&summary).unwrap();
        assert!(body.contains(&unstarted));
        assert!(footer.starts_with(concat!(
            "\n對照組（近 30 天，依帳號去重）：通過驗證 1 人、可信任 2 人、一般 3 人",
            "\n入群時已查到個人檔案特徵：4/5 人（近 30 天）\n\n",
        )));
        assert!(footer.contains("／逾時未驗證"));
        assert!(footer.contains(&format!("\n{chat}\u{3000}1\u{ff0f}2\u{ff0f}0\u{ff0f}3\u{ff0f}5")));
        assert!(text.encode_utf16().count() <= 4096);

        proposal.candidate.counts.unstarted_timeout = Default::default();
        let text = learner_digest("", &[], &[proposal], &metrics, [0; 4], [0; 3], [0; 2]);
        assert!(!text.contains(&unstarted));
        assert!(!text.contains("／逾時未驗證"));
    }

    #[test]
    fn legacy_web_constants_and_functions_match_zh_tw_byte_for_byte() {
        let zh = group(Locale::ZhTw);
        assert_eq!(WEB_GONE, zh.web_gone);
        assert_eq!(WEB_GONE, "這個驗證已經結束了，請回到 Telegram。");
        assert_eq!(WEB_EXPIRED, zh.web_expired);
        assert_eq!(WEB_EXPIRED, "驗證已逾時，請回到 Telegram 重新開始。");
        assert_eq!(WEB_AUTH, zh.web_auth);
        assert_eq!(WEB_AUTH, "無法確認你的 Telegram 身分，請從 Telegram 內重新開啟。");
        assert_eq!(WEB_NOT_YOURS, zh.web_not_yours);
        assert_eq!(WEB_NOT_YOURS, "這不是你的驗證，請點自己那則訊息裡的按鈕。");
        assert_eq!(WEB_STALE, zh.web_stale);
        assert_eq!(WEB_STALE, "這個頁面已過期，請回到 Telegram 重新開啟。");
        assert_eq!(WEB_QUERY, zh.web_query);
        assert_eq!(WEB_QUERY, "無法對應到這次入群申請，請重新申請。");
        assert_eq!(WEB_CHAT, zh.web_chat);
        assert_eq!(WEB_CHAT, "無法對應到這個群組，請重新開啟。");
        assert_eq!(WEB_CAP_DOWN, zh.web_cap_down);
        assert_eq!(WEB_CAP_DOWN, "驗證服務正在啟動，請稍後再試。");
        assert_eq!(WEB_PAGE_TOKEN, zh.web_page_token);
        assert_eq!(WEB_PAGE_TOKEN, "頁面憑證無效，請重新開啟。");
        assert_eq!(WEB_WAITING_REVIEW, zh.web_waiting_review);
        assert_eq!(WEB_WAITING_REVIEW, "已轉交管理員確認，請稍候。");
        assert_eq!(WEB_MISSING_CAP_TOKEN, zh.web_missing_cap_token);
        assert_eq!(WEB_MISSING_CAP_TOKEN, "驗證資料不完整，請重試。");
        assert_eq!(WEB_RESULT_UNBOUND, zh.web_result_unbound);
        assert_eq!(WEB_RESULT_UNBOUND, "這份驗證結果不屬於這次驗證，請重新驗證。");
        assert_eq!(WEB_RETRY, zh.web_retry);
        assert_eq!(WEB_RETRY, "驗證沒有成功，請再試一次。");
        assert_eq!(WEB_BAD_JSON, zh.web_bad_json);
        assert_eq!(WEB_BAD_JSON, "請求格式錯誤。");
        assert_eq!(WEB_RATE, zh.web_rate);
        assert_eq!(WEB_RATE, "操作太頻繁了，請稍後再試。");
        assert_eq!(WEB_REVIEW_BUSY, zh.web_review_busy);
        assert_eq!(
            WEB_REVIEW_BUSY,
            "群組管理員目前忙碌中，暫時無法送出新的審核請求，請稍後再試。"
        );
        assert_eq!(WEB_SID, zh.web_sid);
        assert_eq!(WEB_SID, "驗證連結無效。");
        assert_eq!(WEB_WAITING_ADMIN, zh.web_waiting_admin);
        assert_eq!(WEB_WAITING_ADMIN, "這個驗證正在等待管理員確認。");
        assert_eq!(WEB_SIZE, zh.web_size);
        assert_eq!(WEB_SIZE, "資料太大。");
        assert_eq!(WEB_CHALLENGES, zh.web_challenges);
        assert_eq!(WEB_CHALLENGES, "嘗試次數太多，請回到 Telegram 重新開始。");
        assert_eq!(WEB_UNBOUND, zh.web_unbound);
        assert_eq!(WEB_UNBOUND, "驗證資料不屬於這次驗證，請重新整理。");

        assert_eq!(
            web_review_message("direct"),
            web_review_message_in(Locale::ZhTw, "direct")
        );
        assert_eq!(web_review_message("direct"), "已通知群組管理員協助，請回到群組等待。");
        assert_eq!(
            web_review_message("guard"),
            web_review_message_in(Locale::ZhTw, "guard")
        );
        assert_eq!(
            web_review_message("guard"),
            "已轉交管理員審核你的入群申請，請耐心等候。"
        );

        assert_eq!(
            web_already_decided("passed"),
            web_already_decided_in(Locale::ZhTw, "passed")
        );
        assert_eq!(web_already_decided("passed"), "你已經通過驗證了，可以回到群組。");
        assert_eq!(
            web_already_decided("failed"),
            web_already_decided_in(Locale::ZhTw, "failed")
        );
        assert_eq!(
            web_already_decided("expired"),
            "這次驗證已經結束（逾時或已被處理），請回到 Telegram 重新加入。"
        );
        assert_eq!(web_already_decided("cancelled"), WEB_GONE);

        assert_eq!(web_failed(3600), web_failed_in(Locale::ZhTw, 3600));
        assert_eq!(web_failed(3600), "沒有通過驗證，1 小時後才能再試。");
    }

    #[test]
    fn web_helpers_localize_across_all_five_locales() {
        for locale in ALL {
            let catalog = group(locale);
            assert_eq!(web_review_message_in(locale, "direct"), catalog.web_review_direct);
            assert_eq!(web_review_message_in(locale, "classic"), catalog.web_review_request);
            assert_eq!(web_already_decided_in(locale, "passed"), catalog.web_already_passed);
            assert_eq!(web_already_decided_in(locale, "failed"), catalog.web_already_ended);
            assert_eq!(web_already_decided_in(locale, "expired"), catalog.web_already_ended);
            assert_eq!(web_already_decided_in(locale, "cancelled"), catalog.web_gone);

            let failed_1h = web_failed_in(locale, 3600);
            assert!(failed_1h.contains(&minutes_in(locale, 3600)), "{locale}: {failed_1h}");
            assert!(!failed_1h.contains("{ban_duration}"), "{locale}: {failed_1h}");
        }
        assert!(web_failed_in(Locale::Ru, 60).contains("1 минута"));
        assert!(web_failed_in(Locale::Ru, 120).contains("2 минуты"));
        assert!(web_failed_in(Locale::Ru, 300).contains("5 минут"));
    }
}
