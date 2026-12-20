//! Status emoji on private getChat profiles, independent of message custom emoji.

use crate::tg::types::Chat;

pub(crate) use crate::db::status::{
    active_rule, enabled, explicit_rule, list, record, remove, revoke, same_pack, scanning, teach,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StatusRule {
    pub(crate) id: i64,
    pub(crate) explicit: bool,
    pub(crate) count: usize,
    pub(crate) emoji_id: Option<String>,
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().is_ok()
}

pub(crate) fn emoji(profile: &Chat, user: i64, now: i64) -> Option<&str> {
    if user <= 0 || profile.id != user || profile.kind != "private" {
        return None;
    }
    if let Some(expiry) = profile.raw.get("emoji_status_expiration_date")
        && expiry.as_i64()? <= now
    {
        return None;
    }
    let id = profile.raw.get("emoji_status_custom_emoji_id")?.as_str()?;
    valid_id(id).then_some(id)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn require_the_current_private_profile_and_a_canonical_id() {
        let mut profile = Chat::from_raw(json!({
            "id":42,"type":"private","emoji_status_custom_emoji_id":"123"
        }));
        assert_eq!(emoji(&profile, 42, 100), Some("123"));
        assert_eq!(emoji(&profile, 43, 100), None);
        profile.kind = "channel".into();
        assert_eq!(emoji(&profile, 42, 100), None);
        profile.kind = "private".into();
        profile.raw["emoji_status_expiration_date"] = json!(101);
        assert_eq!(emoji(&profile, 42, 100), Some("123"));
        assert_eq!(emoji(&profile, 42, 101), None);
        for invalid in [json!(null), json!("200"), json!(true), json!(10.5)] {
            profile.raw["emoji_status_expiration_date"] = invalid;
            assert_eq!(emoji(&profile, 42, 100), None);
        }
        profile.raw["emoji_status_expiration_date"] = json!(101);
        for invalid in ["", "0", "012", "+12", "-12", "12 ", "１２", "18446744073709551616"] {
            profile.raw["emoji_status_custom_emoji_id"] = json!(invalid);
            assert_eq!(emoji(&profile, 42, 100), None);
        }
        profile.raw["emoji_status_custom_emoji_id"] = json!(123);
        assert_eq!(emoji(&profile, 42, 100), None);
    }
}
