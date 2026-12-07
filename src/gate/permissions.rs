//! Verification mutes, probation, and preservation of earlier Telegram restrictions.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::parse_decimal_i64;
use crate::db::Session;
use crate::tg::types::{ChatMember, ChatPermissions, User};
use crate::tg::{Bot, TgError};

pub(super) const TELEGRAM_MIN_UNTIL_SECS: i64 = 30;
const RETRY_DELAYS: [i64; 4] = [30, 120, 600, 1800];

pub const NO_PERMISSIONS: ChatPermissions = ChatPermissions {
    can_send_messages: false,
    can_send_audios: false,
    can_send_documents: false,
    can_send_photos: false,
    can_send_videos: false,
    can_send_video_notes: false,
    can_send_voice_notes: false,
    can_send_polls: false,
    can_send_other_messages: false,
    can_add_web_page_previews: false,
    can_react_to_messages: false,
    can_edit_tag: false,
    can_change_info: false,
    can_invite_users: false,
    can_pin_messages: false,
    can_manage_topics: false,
};

pub const ALL_PERMISSIONS: ChatPermissions = ChatPermissions {
    can_send_messages: true,
    can_send_audios: true,
    can_send_documents: true,
    can_send_photos: true,
    can_send_videos: true,
    can_send_video_notes: true,
    can_send_voice_notes: true,
    can_send_polls: true,
    can_send_other_messages: true,
    can_add_web_page_previews: true,
    can_react_to_messages: true,
    can_edit_tag: true,
    can_change_info: true,
    can_invite_users: true,
    can_pin_messages: true,
    can_manage_topics: true,
};

#[derive(Serialize, Deserialize)]
struct Restriction {
    perms: ChatPermissions,
    #[serde(default, deserialize_with = "snapshot_until")]
    until: i64,
}

fn snapshot_until<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    match Value::deserialize(deserializer)? {
        Value::Null => Ok(0),
        Value::Number(value) => value
            .as_i64()
            .ok_or_else(|| serde::de::Error::custom("invalid restriction time")),
        Value::String(value) if value.is_empty() => Ok(0),
        Value::String(value) => {
            parse_decimal_i64(&value).ok_or_else(|| serde::de::Error::custom("invalid restriction time"))
        }
        _ => Err(serde::de::Error::custom("invalid restriction time")),
    }
}

fn member_permissions(member: &ChatMember) -> ChatPermissions {
    member.permissions().unwrap_or_else(|| {
        // A nullable or unrecognised field must not erase other existing permissions.
        let bools = member
            .raw
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, value)| value.is_boolean())
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        serde_json::from_value(Value::Object(bools)).unwrap_or_default()
    })
}

pub fn restriction_snapshot(member: &ChatMember) -> Option<String> {
    (member.status == "restricted").then(|| {
        let snapshot = Restriction {
            perms: member_permissions(member),
            until: member.until_date.unwrap_or_default(),
        };
        serde_json::to_string(&snapshot).expect("restriction consists of integer and boolean values")
    })
}

pub fn is_our_mute(member: &ChatMember) -> bool {
    member.status == "restricted" && member_permissions(member) == NO_PERMISSIONS
}

pub(super) fn is_verification_mute(member: &ChatMember) -> bool {
    is_our_mute(member) && member.until_date.unwrap_or_default() == 0
}

pub(crate) fn permission_changed(old: &ChatMember, new: &ChatMember) -> bool {
    old.status != new.status
        || (new.status == "restricted"
            && (old.is_member != new.is_member
                || old.until_date.unwrap_or_default() != new.until_date.unwrap_or_default()
                || member_permissions(old) != member_permissions(new)))
}

/// A pass restores the earlier admin restrictions which were replaced by our own mute or ban.
pub fn choose_restore(prior: Option<&Session>, own: Option<&Session>, member: Option<&ChatMember>) -> Option<String> {
    let current = member.and_then(restriction_snapshot);
    let Some(prior) = prior.filter(|session| session.kind == "direct") else {
        return current;
    };
    let still_ours = member.is_none_or(is_our_mute);
    if (own.is_some_and(|own| own.sid == prior.sid) || prior.status == "cancelled") && still_ours {
        return prior.restore_perms.clone();
    }
    if matches!(prior.status.as_str(), "failed" | "expired") && current.is_none() {
        return prior.restore_perms.clone();
    }
    current
}

pub fn permissions_after_pass(restore: Option<&str>, now: i64) -> (ChatPermissions, Option<i64>) {
    restriction_after(restore, now.saturating_add(TELEGRAM_MIN_UNTIL_SECS)).unwrap_or((ALL_PERMISSIONS, None))
}

pub(super) fn restriction_after(restore: Option<&str>, cutoff: i64) -> Option<(ChatPermissions, Option<i64>)> {
    let snapshot: Restriction = serde_json::from_str(restore?).ok()?;
    let until = (snapshot.until != 0).then_some(snapshot.until);
    until
        .is_none_or(|until| until > cutoff)
        .then_some((snapshot.perms, until))
}

#[derive(Serialize, Deserialize)]
pub(super) struct PermissionAdmin {
    pub id: i64,
    pub name: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct PermissionPayload {
    pub sid: String,
    pub permissions: ChatPermissions,
    pub until_date: Option<i64>,
    pub admin: Option<PermissionAdmin>,
}

pub(super) fn plan_permissions(
    session: &Session,
    admin: Option<&User>,
    now: i64,
    probation_seconds: i64,
    probation_allow_photos: bool,
) -> (&'static str, PermissionPayload) {
    let (kind, permissions, until_date) =
        if let Some((permissions, until)) = restriction_after(session.restore_perms.as_deref(), now) {
            ("restore", permissions, until)
        } else if probation_seconds > 0 {
            let permissions = ChatPermissions {
                can_send_messages: true,
                can_send_photos: probation_allow_photos,
                ..NO_PERMISSIONS
            };
            ("probation", permissions, Some(now.saturating_add(probation_seconds)))
        } else {
            ("lift", ALL_PERMISSIONS, None)
        };
    let admin = admin.map(|user| PermissionAdmin {
        id: user.id,
        name: user_name(user),
    });
    (
        kind,
        PermissionPayload {
            sid: session.sid.clone(),
            permissions,
            until_date,
            admin,
        },
    )
}

pub(super) async fn apply_permission(
    bot: &Bot,
    chat_id: i64,
    user_id: i64,
    payload: &PermissionPayload,
    now: i64,
) -> Result<bool, TgError> {
    // Telegram treats restrictions shorter than 30 seconds as permanent.
    let (permissions, until) = if payload
        .until_date
        .is_some_and(|until| until.saturating_sub(now) < TELEGRAM_MIN_UNTIL_SECS)
    {
        (&ALL_PERMISSIONS, None)
    } else {
        (&payload.permissions, payload.until_date)
    };
    bot.restrict_chat_member(chat_id, user_id, permissions, until).await
}

pub(super) fn retry_delay(previous_failures: i64) -> Option<i64> {
    RETRY_DELAYS.get(usize::try_from(previous_failures).ok()?).copied()
}

pub(super) fn user_name(user: &User) -> String {
    let Some(last) = user.last_name.as_deref().filter(|name| !name.is_empty()) else {
        return user.first_name.clone();
    };
    if user.first_name.is_empty() {
        return last.to_owned();
    }
    format!("{} {last}", user.first_name)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::tg::testing::FakeTelegram;

    const NOW: i64 = 1_700_000_000;
    const CHAT: i64 = -1001234567890;
    const USER: i64 = 42;

    fn session(restore_perms: Option<String>) -> Session {
        Session {
            sid: "fixture-session".to_owned(),
            kind: "direct".to_owned(),
            chat_id: CHAT,
            chat_title: "Example".to_owned(),
            user_id: USER,
            user_name: "Example Member".to_owned(),
            query_id: None,
            user_chat_id: None,
            prompt_message_id: None,
            prompt_at: None,
            status: "pending".to_owned(),
            created_at: NOW - 100,
            expires_at: NOW + 200,
            page_token_hash: None,
            page_ip: None,
            page_ua: None,
            challenges: 0,
            attempts: 0,
            review_requested: 0,
            decided_at: None,
            reason: None,
            flags: None,
            restore_perms,
        }
    }

    fn admin_restriction(until: i64) -> String {
        serde_json::to_string(&Restriction {
            perms: ChatPermissions {
                can_send_polls: true,
                ..NO_PERMISSIONS
            },
            until,
        })
        .unwrap()
    }

    #[test]
    fn zero_probation_lifts_every_permission_without_deadline() {
        let (kind, payload) = plan_permissions(&session(None), None, NOW, 0, true);
        assert_eq!(kind, "lift");
        assert_eq!(payload.sid, "fixture-session");
        assert_eq!(payload.permissions, ALL_PERMISSIONS);
        assert_eq!(payload.until_date, None);
        assert!(payload.admin.is_none());
    }

    #[test]
    fn probation_allows_only_text_and_optionally_photos() {
        for photos in [true, false] {
            let (kind, payload) = plan_permissions(&session(None), None, NOW, 3600, photos);
            assert_eq!(kind, "probation");
            assert_eq!(payload.until_date, Some(NOW + 3600));
            let json = serde_json::to_value(payload.permissions).unwrap();
            assert_eq!(json["can_send_messages"], true);
            assert_eq!(json["can_send_photos"], photos);
            for (name, value) in json.as_object().unwrap() {
                if name != "can_send_messages" && name != "can_send_photos" {
                    assert_eq!(*value, false, "probation denied {name}");
                }
            }
        }
    }

    #[test]
    fn existing_admin_restriction_wins_and_payload_survives_storage() {
        let admin = User::from_raw(json!({"id":8,"first_name":"Group","last_name":"Admin"}));
        for until in [0, NOW + 25, NOW + 600] {
            let (kind, payload) =
                plan_permissions(&session(Some(admin_restriction(until))), Some(&admin), NOW, 3600, true);
            assert_eq!(kind, "restore");
            let encoded = serde_json::to_string(&payload).unwrap();
            let restored: PermissionPayload = serde_json::from_str(&encoded).unwrap();
            assert_eq!(restored.sid, "fixture-session");
            assert_eq!(restored.until_date, (until != 0).then_some(until));
            assert_eq!(
                restored.permissions,
                ChatPermissions {
                    can_send_polls: true,
                    ..NO_PERMISSIONS
                }
            );
            let actor = restored.admin.unwrap();
            assert_eq!((actor.id, actor.name.as_str()), (8, "Group Admin"));
        }
    }

    #[test]
    fn expired_admin_restriction_is_absent_when_planning_probation() {
        let (kind, payload) = plan_permissions(&session(Some(admin_restriction(NOW))), None, NOW, 3600, false);
        assert_eq!(kind, "probation");
        assert_eq!(payload.until_date, Some(NOW + 3600));
        assert!(payload.permissions.can_send_messages);
        assert!(!payload.permissions.can_send_polls);
    }

    #[tokio::test]
    async fn remote_attempts_keep_absolute_deadline_then_lift_near_expiry() {
        let fake = Arc::new(FakeTelegram::default());
        let bot = Bot::new(fake.clone(), 91, "example_bot");
        let (_, payload) = plan_permissions(&session(None), None, NOW, 180, true);
        fake.push_result("restrictChatMember", Err(TgError::new(500, "fixture transient fault")));
        assert!(apply_permission(&bot, CHAT, USER, &payload, NOW).await.is_err());
        assert_eq!(fake.calls().len(), 1);
        for time in [NOW + 30, NOW + 150, NOW + 151, NOW + 181] {
            assert!(apply_permission(&bot, CHAT, USER, &payload, time).await.unwrap());
        }
        let calls = fake.calls();
        for (index, (method, body)) in calls.iter().enumerate() {
            assert_eq!(method, "restrictChatMember");
            assert_eq!(body["use_independent_chat_permissions"], true);
            if index < 3 {
                assert_eq!(body["until_date"], NOW + 180);
                assert_eq!(body["permissions"]["can_add_web_page_previews"], false);
            } else {
                assert!(body.get("until_date").is_none());
                assert_eq!(body["permissions"], serde_json::to_value(ALL_PERMISSIONS).unwrap());
            }
        }
    }

    #[test]
    fn backoff_is_bounded_by_the_four_retry_delays() {
        assert_eq!(
            (0..=4).map(retry_delay).collect::<Vec<_>>(),
            [Some(30), Some(120), Some(600), Some(1800), None]
        );
        assert_eq!(retry_delay(-1), None);
    }

    #[test]
    fn admin_changes_ignore_metadata_but_detect_status_permissions_and_duration() {
        let before = ChatMember::from_raw(json!({
            "status":"restricted", "is_member":true, "user":{"id":USER}, "can_send_messages":true,
        }));
        let mut changed = before.clone();
        changed.raw["user"]["first_name"] = json!("Different display name");
        changed.until_date = Some(0);
        assert!(!permission_changed(&before, &changed));
        changed.until_date = Some(NOW + 100);
        assert!(permission_changed(&before, &changed));
        changed.until_date = None;
        changed.raw["can_send_messages"] = json!(false);
        assert!(permission_changed(&before, &changed));
        changed = before.clone();
        changed.is_member = false;
        assert!(permission_changed(&before, &changed));
        changed.status = "left".to_owned();
        assert!(permission_changed(&before, &changed));
    }
}
