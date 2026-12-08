//! User-facing strings from the Python bot. Telegram messages use HTML.

use std::fmt::Write as _;

use crate::db::moderation::Case;
use crate::model::Authored;
use crate::spam::Tenure;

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

pub fn minutes(seconds: i64) -> String {
    match seconds {
        ..60 => format!("{seconds} 秒"),
        60..3600 => format!("{} 分鐘", seconds / 60),
        3600..86_400 => format!("{} 小時", seconds / 3600),
        _ => format!("{} 天", seconds / 86_400),
    }
}

pub fn duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let hours = seconds / 3600;
    let minutes = seconds / 60 % 60;
    let seconds = seconds % 60;
    match (hours, minutes, seconds) {
        (0, 0, seconds) => format!("{seconds} 秒"),
        (0, minutes, 0) => format!("{minutes} 分鐘"),
        (0, minutes, seconds) => format!("{minutes} 分 {seconds} 秒"),
        (hours, 0, _) => format!("{hours} 小時"),
        (hours, minutes, _) => format!("{hours} 小時 {minutes} 分"),
    }
}

pub fn raid_notice() -> String {
    "🚨 偵測到大量帳號同時加入，入群驗證暫停中。新加入的成員會先被移出，請過幾分鐘再重新加入。\n🚨 A flood of new accounts is joining, so verification is paused. New members are removed for now; please try joining again in a few minutes."
        .to_owned()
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
    format!(
        "⚠️ 群組 <code>{chat_id}</code> 無法移出突襲期間待處理的 {user_mention}，我已嘗試解除禁言，請管理員手動確認。"
    )
}

pub(super) const RAID_ON: &str = "🚨 已手動開啟突襲模式，關閉前不會自動結束。";
pub(super) const RAID_OFF: &str = "✅ 已關閉突襲模式。";
pub(super) const RAID_ALREADY_OFF: &str = "突襲模式本來就沒有開啟。";
pub(super) const RAID_INACTIVE: &str = "突襲模式未開啟。";
pub(super) const RAID_NONE: &str = "目前沒有群組在突襲模式。";
pub(super) const RAID_USAGE: &str = "用法：/raid on、/raid off 或 /raid status（管理員聊天室需加上群組 ID）。";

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

pub fn join_prompt(user_mention: &str, timeout: i64) -> String {
    format!(
        "👋 歡迎 {}！\n為了擋掉廣告機器人，請在 <b>{}</b>內點下方按鈕完成真人驗證。\n驗證完成前暫時無法發言，逾時會被移出群組。",
        user_mention,
        minutes(timeout)
    )
}

pub fn join_prompt_review(user_mention: &str) -> String {
    format!("⚠️ {user_mention} 的驗證需要管理員確認。\n管理員請用下方按鈕放行或移出。")
}

pub fn passed_notice(user_mention: &str) -> String {
    format!("✅ {user_mention} 已通過驗證，歡迎加入！")
}

pub fn failed_notice(user_mention: &str, ban_seconds: i64) -> String {
    format!(
        "🚫 {user_mention} 未通過驗證，已移出群組（{}內無法再加入）。",
        minutes(ban_seconds)
    )
}

pub fn expired_notice(user_mention: &str, ban_seconds: i64) -> String {
    format!(
        "⌛ {user_mention} 驗證逾時，已移出群組（{}內無法再加入）。",
        minutes(ban_seconds)
    )
}

pub fn second_strike_notice(user_mention: &str) -> String {
    format!("⌛ {user_mention} 再次逾時未開始驗證，已移出群組並永久封鎖。")
}

pub fn admin_passed_notice(admin_mention: &str, user_mention: &str) -> String {
    format!("✅ {admin_mention} 已放行 {user_mention}。")
}

pub fn admin_kicked_notice(admin_mention: &str, user_mention: &str) -> String {
    format!("❎ {admin_mention} 已將 {user_mention} 移出群組並永久封鎖。")
}

pub fn lift_failed(user_mention: &str) -> String {
    format!("⚠️ {user_mention} 已通過驗證，但我無法解除禁言，請管理員手動解除。")
}

pub fn web_review_message(kind: &str) -> &'static str {
    if kind == "direct" {
        "已通知群組管理員協助，請回到群組等待。"
    } else {
        "已轉交管理員審核你的入群申請，請耐心等候。"
    }
}

pub fn web_already_decided(status: &str) -> &'static str {
    match status {
        "passed" => "你已經通過驗證了，可以回到群組。",
        "failed" | "expired" => "這次驗證已經結束（逾時或已被處理），請回到 Telegram 重新加入。",
        _ => WEB_GONE,
    }
}

pub fn web_failed(ban_seconds: i64) -> String {
    format!("沒有通過驗證，{}後才能再試。", minutes(ban_seconds))
}

pub fn private_verify(chat_title: &str, timeout_left: i64) -> String {
    format!(
        "你正在加入「{}」。\n請在 <b>{}</b>內點下方按鈕完成真人驗證，整個過程只需要幾秒鐘。",
        escape(chat_title),
        minutes(timeout_left.max(1))
    )
}

pub fn private_join_request(chat_title: &str, timeout: i64) -> String {
    format!(
        "你申請加入「{}」。\n請在 <b>{}</b>內點下方按鈕完成真人驗證，通過後會自動核准。",
        escape(chat_title),
        minutes(timeout)
    )
}

pub fn private_passed(chat_title: &str) -> String {
    format!("✅ 驗證成功！你現在可以在「{}」發言了。", escape(chat_title))
}

pub fn private_request_passed(chat_title: &str) -> String {
    format!("✅ 驗證成功！你的入群申請已核准，歡迎加入「{}」。", escape(chat_title))
}

pub fn private_failed(chat_title: &str, ban_seconds: i64) -> String {
    format!(
        "🚫 你沒有通過「{}」的驗證，{}後才能重新加入。如果你是真人，請聯絡群組管理員。",
        escape(chat_title),
        minutes(ban_seconds)
    )
}

pub fn kick_need_days(min_days: i64, days: i64) -> String {
    format!("群友需要入群滿 <b>{min_days}</b> 天才能使用 /kick（你目前入群 {days} 天）。")
}

pub fn kick_target_too_old(target_mention: &str, days: i64, max_days: i64) -> String {
    format!("{target_mention} 已入群 {days} 天（超過 {max_days} 天），群友無法擊落，請管理員處理。")
}

pub fn kick_cooldown(remaining: i64) -> String {
    format!(
        "⏳ 冷卻中，還要等 {}。\n看到廣告可以請其他群友幫忙擊落。",
        duration(remaining)
    )
}

pub fn kick_confirm(target_mention: &str) -> String {
    format!("確定要擊落 {target_mention} 嗎？\n\n<b>這個功能只能用來處理廣告帳號，請勿意氣用事。</b>")
}

fn deleted_notice(deleted: usize) -> String {
    if deleted == 0 {
        String::new()
    } else {
        format!("，並清除 {deleted} 則訊息")
    }
}

pub fn kick_done(actor_mention: &str, target_mention: &str, deleted: usize) -> String {
    format!(
        "🎯 {actor_mention} 已擊落 {target_mention}{}。",
        deleted_notice(deleted)
    )
}

pub fn kick_partial(actor_mention: &str, target_mention: &str) -> String {
    format!("{actor_mention} 已刪除廣告訊息，但封鎖 {target_mention} 失敗。")
}

pub fn admin_ban_done(target_mention: &str, deleted: usize) -> String {
    format!("🔨 已封鎖 {target_mention}{}。", deleted_notice(deleted))
}

pub fn channel_banned(name: &str) -> String {
    format!("🔨 已封鎖頻道「{}」。", escape(name))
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

pub const BTN_VERIFY: &str = "🛡️ 開始驗證";
pub const BTN_ADMIN_PASS: &str = "✅ 管理員放行";
pub const BTN_ADMIN_KICK: &str = "❎ 管理員移出";
pub const ADMIN_ONLY: &str = "只有管理員可以操作這個按鈕。";
pub const SESSION_GONE: &str = "這個驗證已經結束了。";
pub const DONE: &str = "已處理";
pub const BTN_OPEN_APP: &str = "🛡️ 開始驗證";
pub const LINK_INVALID: &str = "這個驗證連結已經失效了。如果你還沒進群，請重新加入群組再試一次。";
pub const LINK_NOT_YOURS: &str = "這不是你的驗證連結喔，請點自己那則歡迎訊息裡的按鈕。";
pub const ALREADY_PASSED: &str = "你已經通過驗證了，可以回群組聊天囉！";
pub const KICK_NEED_REPLY: &str = "用法：回覆廣告訊息輸入 /kick，或輸入 /kick 再 @ 對方（可以從成員清單點選）。";
pub const KICK_SELF: &str = "不能擊落自己喔 🙃";
pub const KICK_BOT_SELF: &str = "想擊落我？沒那麼容易 😼";
pub const KICK_TARGET_ADMIN: &str = "不能擊落管理員。";
pub const KICK_UNKNOWN_TARGET: &str = "無法辨識要擊落的對象。";
pub const KICK_CHANNEL_ADMIN_ONLY: &str = "封鎖頻道身分只有管理員可以操作。";
pub const KICK_NOT_MEMBER: &str = "你不是這個群組的成員，請先加入群組。";
pub const KICK_FAILED: &str = "擊落失敗，請確認我有封鎖成員的權限。";
pub const KICK_TARGET_UNKNOWN_TENURE: &str = "無法確認對方的入群時間（可能是我上線前就在群裡的成員），請管理員處理。";
pub const BTN_KICK_CONFIRM: &str = "🎯 是廣告，擊落！";
pub const BTN_KICK_CANCEL: &str = "🙈 手滑了";
pub const KICK_NOT_YOURS: &str = "這不是你的操作。";
pub const KICK_CANCELLED: &str = "已取消。";
pub const KICK_STALE: &str = "這個擊落請求已經處理過了。";
pub const KICK_EXPIRED: &str = "⌛ 擊落確認已逾時，需要的話請重新使用 /kick。";
pub const PERMISSION_DENIED: &str = "權限不足，只有管理員可以使用這個指令。";
pub const ANONYMOUS_MODERATION_DENIED: &str = "匿名管理員中有人沒有封鎖權限，請改用本人帳號操作。";
pub const UNBAN_USAGE: &str = "用法：/unban 會列出最近的封鎖名單；也可以 /unban @使用者名稱 或 /unban 名字。";
pub const UNBAN_LIST_TITLE: &str = "最近被封鎖的成員，點按鈕解除封鎖：";
pub const UNBAN_LIST_EMPTY: &str = "目前沒有我記錄的封鎖名單。也可以輸入 /unban @使用者名稱 或 /unban 名字。";
pub const UNBAN_PICK: &str = "找到多位符合的成員，請選擇要解除封鎖的人：";
pub const ADMIN_ONLY_COMMAND: &str = "只有能封鎖成員的管理員可以操作。";
pub const BTN_REJOIN: &str = "重新加入群組";
pub const ENABLED: &str = "🛡️ 入群驗證已啟用。\n新成員加入時會先禁言，完成真人驗證後自動解除。輸入 /help 查看指令。";
pub const NOT_ALLOWED_CHAT: &str = "這個機器人只服務特定群組，現在自動離開。";

pub const HELP_PRIVATE: &str = concat!(
    "我是入群驗證機器人 🛡️\n\n",
    "新成員加入群組時，我會先暫時禁言，請對方完成一次真人驗證（Cap 工作量證明＋瀏覽器檢查），",
    "通過後自動解除，擋掉自動加群的廣告機器人。\n\n",
    "<b>群組指令</b>\n",
    "/kick － 擊落廣告帳號：永久封鎖對方，並刪掉他 48 小時內的訊息。回覆廣告訊息，或輸入 /kick @對方。\n",
    "　• 管理員：立即生效，可以擊落任何非管理員成員。\n",
    "　• 群友：入群滿 30 天才能用，只能擊落入群未滿 30 天的人，要按確認，用完要冷卻。\n",
    "/unban － 管理員專用，解除封鎖。直接輸入會列出最近的封鎖名單，點按鈕即可；也可以 /unban @對方 或 /unban 名字。\n",
    "/help － 顯示這段說明",
);

pub const HELP_GROUP: &str = concat!(
    "<b>指令列表</b>\n",
    "/kick － 擊落廣告帳號（永久封鎖＋刪除他 48 小時內的訊息）：回覆廣告訊息或 /kick @對方\n",
    "　• 管理員：立即生效，對象不限（管理員除外）\n",
    "　• 群友：需入群滿 30 天、只能擊落入群未滿 30 天的人，要按確認，有冷卻\n",
    "/unban － 管理員專用，解除封鎖：直接輸入會列出封鎖名單\n",
    "/help － 顯示這段說明",
);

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

pub const WEB_GONE: &str = "這個驗證已經結束了，請回到 Telegram。";
pub const WEB_EXPIRED: &str = "驗證已逾時，請回到 Telegram 重新開始。";
pub const WEB_AUTH: &str = "無法確認你的 Telegram 身分，請從 Telegram 內重新開啟。";
pub const WEB_NOT_YOURS: &str = "這不是你的驗證，請點自己那則訊息裡的按鈕。";
pub const WEB_STALE: &str = "這個頁面已過期，請回到 Telegram 重新開啟。";
pub const WEB_QUERY: &str = "無法對應到這次入群申請，請重新申請。";
pub const WEB_CHAT: &str = "無法對應到這個群組，請重新開啟。";
pub const WEB_CAP_DOWN: &str = "驗證服務正在啟動，請稍後再試。";
pub const WEB_PAGE_TOKEN: &str = "頁面憑證無效，請重新開啟。";
pub const WEB_WAITING_REVIEW: &str = "已轉交管理員確認，請稍候。";
pub const WEB_MISSING_CAP_TOKEN: &str = "驗證資料不完整，請重試。";
pub const WEB_RESULT_UNBOUND: &str = "這份驗證結果不屬於這次驗證，請重新驗證。";
pub const WEB_RETRY: &str = "驗證沒有成功，請再試一次。";

pub const WEB_BAD_JSON: &str = "請求格式錯誤。";
pub const WEB_RATE: &str = "操作太頻繁了，請稍後再試。";
pub const WEB_REVIEW_BUSY: &str = "群組管理員目前忙碌中，暫時無法送出新的審核請求，請稍後再試。";
pub const WEB_SID: &str = "驗證連結無效。";
pub const WEB_WAITING_ADMIN: &str = "這個驗證正在等待管理員確認。";
pub const WEB_SIZE: &str = "資料太大。";
pub const WEB_CHALLENGES: &str = "嘗試次數太多，請回到 Telegram 重新開始。";
pub const WEB_UNBOUND: &str = "驗證資料不屬於這次驗證，請重新整理。";

pub(super) const MOD_AUDIT_HEADER: &str = "🔨 廣告來源已封鎖";
pub(super) const MOD_SHADOW_HEADER: &str = "🛡️ 廣告審核（影子模式）";
pub(super) const MOD_REVIEW_HEADER: &str = "🛡️ 廣告審核";
pub(super) const MOD_AUTO_BAN_NOTICE: &str = "已封鎖廣告來源。";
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

pub(super) fn moderation_card(
    case: &Case,
    authored: &Authored,
    tenure: Tenure,
    edit_age_secs: Option<i64>,
    heading: &str,
    note: Option<&str>,
) -> String {
    let tenure = match tenure {
        Tenure::New => "新成員",
        Tenure::Recent => "近期加入",
        Tenure::Established => "一般成員",
        Tenure::Veteran => "資深或已核准",
        Tenure::Unknown => "入群時間未知",
    };
    let mut text = format!(
        "<b>{heading}</b> #{}\n群組 <code>{}</code>　訊息 <code>{}</code>\n對象 <code>{}</code>　{}　分數 <b>{:.1}</b>",
        case.id, case.chat_id, case.message_id, case.user_id, tenure, case.score,
    );
    if let Some(seconds) = edit_age_secs {
        let _ = write!(text, "\n發出後 {seconds} 秒編輯");
    }
    if let Some(note) = note {
        let _ = write!(text, "\n{note}");
    }
    for (label, content) in [
        ("訊息", Some(authored.text.as_str())),
        ("引用", authored.quote_text.as_deref()),
        ("外部回覆", authored.external_reply_text.as_deref()),
    ] {
        if let Some(content) = content.filter(|content| !content.is_empty()) {
            let _ = write!(text, "\n\n{label}\n<code>{}</code>", moderation_evidence(content, 300));
        }
    }
    if !case.reasons.is_empty() {
        text.push_str("\n\n判斷依據");
    }
    for reason in case.reasons.iter().take(10) {
        let label = match reason.code.as_str() {
            "lexicon" => "廣告用詞",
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
        };
        let _ = write!(
            text,
            "\n• {label} {:+.1}　<code>{}</code>",
            reason.points,
            moderation_evidence(&reason.evidence, 100),
        );
    }
    text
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
    let original: String = original.chars().take(4000).collect();
    format!("{}\n\n<b>{DONE}</b>", escape(&original))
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
    append_learner_evidence(&mut text, evidence_accounts);
    let _ = write!(
        text,
        "\n\n近 7 天：正樣本 {} 則、負樣本 {} 則、影子命中 {} 則、新增且仍在影子模式的規則 {} 條。",
        metrics.positives, metrics.negatives, metrics.hits, metrics.shadow_rules
    );
    const CHAT_BREAKDOWN_LIMIT: usize = 4096 - 192;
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
    if moderator_accounts != 0 || verification_accounts != 0 || unstarted_accounts != 0 || raid_accounts != 0 {
        let _ = write!(
            text,
            "\n\n近 30 天證據群組：管理員移出 {} 人、反覆驗證失敗 {} 人、逾時未開始驗證 {} 人、突襲加入 {} 人。",
            moderator_accounts, verification_accounts, unstarted_accounts, raid_accounts
        );
    }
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

pub(super) fn learner_rule_list(page: &crate::db::learner::RulePage) -> String {
    let mut text = format!(
        "📋 已學習的規則（第 {}／{} 頁）\n影子比對與送審：{}",
        page.page + 1,
        page.pages,
        if page.paused { "已暫停" } else { "已開啟" }
    );
    if page.rules.is_empty() && page.features.is_empty() {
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
    text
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
    let mut text =
        format!("學習規則審查\n群組 {chat}　訊息 {message}\n對象 {sender}\n\n訊息\n{excerpt}\n\n命中學習規則");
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
    use super::learner_digest;
    use crate::db::learner::Metrics;
    use crate::feature_rules::{Candidate, Conjunction, Counts, Proposal};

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

        let text = learner_digest("", &[], std::slice::from_ref(&proposal), &metrics, [1, 4, 6, 0]);
        let (body, footer) = text.split_once(&summary).unwrap();
        assert!(body.contains(&unstarted));
        assert!(footer.starts_with("\n\n"));
        assert!(footer.contains("／逾時未驗證"));
        assert!(footer.contains(&format!("\n{chat}\u{3000}1\u{ff0f}2\u{ff0f}0\u{ff0f}3\u{ff0f}5")));
        assert!(text.encode_utf16().count() <= 4096);

        proposal.candidate.counts.unstarted_timeout = Default::default();
        let text = learner_digest("", &[], &[proposal], &metrics, [0, 0, 0, 0]);
        assert!(!text.contains(&unstarted));
        assert!(!text.contains("／逾時未驗證"));
    }
}
