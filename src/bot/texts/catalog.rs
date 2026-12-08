//! Locale-keyed catalog of group-facing and member-facing strings and templates.

use crate::locale::Locale;

use super::duration::Plural;
use super::{en, ja, ru, zh_cn, zh_tw};

/// All localized group-facing and private-reply strings, templates, and plural unit pieces for one locale.
///
/// Each locale defines a `const GroupCatalog`, so missing fields fail at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupCatalog {
    // List A constants (22)
    pub btn_verify: &'static str,
    pub admin_only: &'static str,
    pub kick_need_reply: &'static str,
    pub kick_self: &'static str,
    pub kick_bot_self: &'static str,
    pub kick_target_admin: &'static str,
    pub kick_unknown_target: &'static str,
    pub kick_channel_admin_only: &'static str,
    pub kick_not_member: &'static str,
    pub kick_failed: &'static str,
    pub kick_target_unknown_tenure: &'static str,
    pub btn_kick_confirm: &'static str,
    pub btn_kick_cancel: &'static str,
    pub kick_not_yours: &'static str,
    pub kick_cancelled: &'static str,
    pub kick_stale: &'static str,
    pub kick_expired: &'static str,
    pub permission_denied: &'static str,
    pub enabled: &'static str,
    pub not_allowed_chat: &'static str,
    pub help_group: &'static str,
    pub mod_auto_ban_notice: &'static str,

    // Private reply constants (7)
    pub btn_open_app: &'static str,
    pub link_invalid: &'static str,
    pub link_not_yours: &'static str,
    pub already_passed: &'static str,
    pub help_private: &'static str,
    pub appeal_received: &'static str,
    pub appeal_repeat: &'static str,

    // Telegram bot profile
    pub bot_description: &'static str,

    // Group & private templates (21)
    pub join_prompt: &'static str,
    pub join_prompt_extra: &'static str,
    pub join_prompt_review: &'static str,
    pub passed_notice: &'static str,
    pub failed_notice: &'static str,
    pub expired_notice: &'static str,
    pub admin_passed_notice: &'static str,
    pub admin_kicked_notice: &'static str,
    pub lift_failed: &'static str,
    pub second_strike_notice: &'static str,
    pub raid_notice: &'static str,
    pub private_verify: &'static str,
    pub private_passed: &'static str,
    pub private_failed: &'static str,
    pub kick_need_days: &'static str,
    pub kick_target_too_old: &'static str,
    pub kick_cooldown: &'static str,
    pub kick_confirm: &'static str,
    pub deleted_notice: &'static str,
    pub kick_done: &'static str,
    pub kick_partial: &'static str,
    pub admin_ban_done: &'static str,
    pub channel_banned: &'static str,

    // Plural unit pieces used by templates (6)
    pub unit_day_one: &'static str,
    pub unit_day_few: &'static str,
    pub unit_day_many: &'static str,
    pub unit_message_one: &'static str,
    pub unit_message_few: &'static str,
    pub unit_message_many: &'static str,

    // Web API messages and templates (26)
    pub web_gone: &'static str,
    pub web_expired: &'static str,
    pub web_auth: &'static str,
    pub web_not_yours: &'static str,
    pub web_stale: &'static str,
    pub web_query: &'static str,
    pub web_chat: &'static str,
    pub web_cap_down: &'static str,
    pub web_page_token: &'static str,
    pub web_waiting_review: &'static str,
    pub web_missing_cap_token: &'static str,
    pub web_result_unbound: &'static str,
    pub web_retry: &'static str,
    pub web_bad_json: &'static str,
    pub web_rate: &'static str,
    pub web_review_busy: &'static str,
    pub web_sid: &'static str,
    pub web_waiting_admin: &'static str,
    pub web_size: &'static str,
    pub web_challenges: &'static str,
    pub web_unbound: &'static str,
    pub web_review_direct: &'static str,
    pub web_review_request: &'static str,
    pub web_already_passed: &'static str,
    pub web_already_ended: &'static str,
    pub web_failed: &'static str,
}

impl GroupCatalog {
    pub(super) const fn day_unit(&self, plural: Plural) -> &'static str {
        match plural {
            Plural::One => self.unit_day_one,
            Plural::Few => self.unit_day_few,
            Plural::Many => self.unit_day_many,
        }
    }

    pub(super) const fn message_unit(&self, plural: Plural) -> &'static str {
        match plural {
            Plural::One => self.unit_message_one,
            Plural::Few => self.unit_message_few,
            Plural::Many => self.unit_message_many,
        }
    }

    #[cfg(test)]
    pub(super) fn entries(&self) -> [(&'static str, &'static str); 85] {
        let Self {
            btn_verify,
            admin_only,
            kick_need_reply,
            kick_self,
            kick_bot_self,
            kick_target_admin,
            kick_unknown_target,
            kick_channel_admin_only,
            kick_not_member,
            kick_failed,
            kick_target_unknown_tenure,
            btn_kick_confirm,
            btn_kick_cancel,
            kick_not_yours,
            kick_cancelled,
            kick_stale,
            kick_expired,
            permission_denied,
            enabled,
            not_allowed_chat,
            help_group,
            mod_auto_ban_notice,
            btn_open_app,
            link_invalid,
            link_not_yours,
            already_passed,
            help_private,
            appeal_received,
            appeal_repeat,
            bot_description,
            join_prompt,
            join_prompt_extra,
            join_prompt_review,
            passed_notice,
            failed_notice,
            expired_notice,
            admin_passed_notice,
            admin_kicked_notice,
            lift_failed,
            second_strike_notice,
            raid_notice,
            private_verify,
            private_passed,
            private_failed,
            kick_need_days,
            kick_target_too_old,
            kick_cooldown,
            kick_confirm,
            deleted_notice,
            kick_done,
            kick_partial,
            admin_ban_done,
            channel_banned,
            unit_day_one,
            unit_day_few,
            unit_day_many,
            unit_message_one,
            unit_message_few,
            unit_message_many,
            web_gone,
            web_expired,
            web_auth,
            web_not_yours,
            web_stale,
            web_query,
            web_chat,
            web_cap_down,
            web_page_token,
            web_waiting_review,
            web_missing_cap_token,
            web_result_unbound,
            web_retry,
            web_bad_json,
            web_rate,
            web_review_busy,
            web_sid,
            web_waiting_admin,
            web_size,
            web_challenges,
            web_unbound,
            web_review_direct,
            web_review_request,
            web_already_passed,
            web_already_ended,
            web_failed,
        } = *self;
        [
            ("btn_verify", btn_verify),
            ("admin_only", admin_only),
            ("kick_need_reply", kick_need_reply),
            ("kick_self", kick_self),
            ("kick_bot_self", kick_bot_self),
            ("kick_target_admin", kick_target_admin),
            ("kick_unknown_target", kick_unknown_target),
            ("kick_channel_admin_only", kick_channel_admin_only),
            ("kick_not_member", kick_not_member),
            ("kick_failed", kick_failed),
            ("kick_target_unknown_tenure", kick_target_unknown_tenure),
            ("btn_kick_confirm", btn_kick_confirm),
            ("btn_kick_cancel", btn_kick_cancel),
            ("kick_not_yours", kick_not_yours),
            ("kick_cancelled", kick_cancelled),
            ("kick_stale", kick_stale),
            ("kick_expired", kick_expired),
            ("permission_denied", permission_denied),
            ("enabled", enabled),
            ("not_allowed_chat", not_allowed_chat),
            ("help_group", help_group),
            ("mod_auto_ban_notice", mod_auto_ban_notice),
            ("btn_open_app", btn_open_app),
            ("link_invalid", link_invalid),
            ("link_not_yours", link_not_yours),
            ("already_passed", already_passed),
            ("help_private", help_private),
            ("appeal_received", appeal_received),
            ("appeal_repeat", appeal_repeat),
            ("bot_description", bot_description),
            ("join_prompt", join_prompt),
            ("join_prompt_extra", join_prompt_extra),
            ("join_prompt_review", join_prompt_review),
            ("passed_notice", passed_notice),
            ("failed_notice", failed_notice),
            ("expired_notice", expired_notice),
            ("admin_passed_notice", admin_passed_notice),
            ("admin_kicked_notice", admin_kicked_notice),
            ("lift_failed", lift_failed),
            ("second_strike_notice", second_strike_notice),
            ("raid_notice", raid_notice),
            ("private_verify", private_verify),
            ("private_passed", private_passed),
            ("private_failed", private_failed),
            ("kick_need_days", kick_need_days),
            ("kick_target_too_old", kick_target_too_old),
            ("kick_cooldown", kick_cooldown),
            ("kick_confirm", kick_confirm),
            ("deleted_notice", deleted_notice),
            ("kick_done", kick_done),
            ("kick_partial", kick_partial),
            ("admin_ban_done", admin_ban_done),
            ("channel_banned", channel_banned),
            ("unit_day_one", unit_day_one),
            ("unit_day_few", unit_day_few),
            ("unit_day_many", unit_day_many),
            ("unit_message_one", unit_message_one),
            ("unit_message_few", unit_message_few),
            ("unit_message_many", unit_message_many),
            ("web_gone", web_gone),
            ("web_expired", web_expired),
            ("web_auth", web_auth),
            ("web_not_yours", web_not_yours),
            ("web_stale", web_stale),
            ("web_query", web_query),
            ("web_chat", web_chat),
            ("web_cap_down", web_cap_down),
            ("web_page_token", web_page_token),
            ("web_waiting_review", web_waiting_review),
            ("web_missing_cap_token", web_missing_cap_token),
            ("web_result_unbound", web_result_unbound),
            ("web_retry", web_retry),
            ("web_bad_json", web_bad_json),
            ("web_rate", web_rate),
            ("web_review_busy", web_review_busy),
            ("web_sid", web_sid),
            ("web_waiting_admin", web_waiting_admin),
            ("web_size", web_size),
            ("web_challenges", web_challenges),
            ("web_unbound", web_unbound),
            ("web_review_direct", web_review_direct),
            ("web_review_request", web_review_request),
            ("web_already_passed", web_already_passed),
            ("web_already_ended", web_already_ended),
            ("web_failed", web_failed),
        ]
    }
}

/// Return the static group-facing catalog for `locale`.
pub const fn group(locale: Locale) -> &'static GroupCatalog {
    match locale {
        Locale::ZhTw => &zh_tw::CATALOG,
        Locale::ZhCn => &zh_cn::CATALOG,
        Locale::En => &en::CATALOG,
        Locale::Ja => &ja::CATALOG,
        Locale::Ru => &ru::CATALOG,
    }
}

/// Single-pass `{key}` template renderer. Substituted values are never re-scanned.
pub(super) fn render(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('}') {
            let key = &after[..end];
            if let Some((_, value)) = vars.iter().find(|(k, _)| *k == key) {
                out.push_str(value);
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push('{');
        rest = after;
    }
    out.push_str(rest);
    out
}
