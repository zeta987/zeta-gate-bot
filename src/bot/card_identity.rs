//! Display data for a card. Only the numeric IDs identify the source and target.

use std::time::Duration;

use crate::db::Db;
use crate::tg::Bot;
use crate::tg::types::Message;

use super::{targets, texts};

const LOOKUP_TIMEOUT: Duration = Duration::from_millis(750);

pub(crate) struct CardIdentity {
    pub(super) chat_id: i64,
    pub(super) title: String,
    pub(super) group_username: Option<String>,
    pub(super) user_id: i64,
    pub(super) name: String,
}

impl CardIdentity {
    pub(crate) fn new(chat_id: i64, title: &str, user_id: i64, name: &str) -> Self {
        Self {
            chat_id,
            title: clean_name(title, chat_id),
            group_username: None,
            user_id,
            name: clean_name(name, user_id),
        }
    }

    pub(crate) fn with_group_username(mut self, username: Option<&str>) -> Self {
        if let Some(username) = username {
            self.group_username = Some(username.to_owned());
        }
        self
    }

    pub(super) async fn from_message(db: &Db, bot: &Bot, chat_id: i64, user_id: i64, source: Option<&Message>) -> Self {
        let source = source.filter(|message| message.chat.id == chat_id);
        let title = source
            .and_then(|message| message.chat.title.as_deref())
            .unwrap_or_default();
        let name = source
            .and_then(|message| {
                message
                    .sender_chat
                    .as_ref()
                    .filter(|chat| chat.id == user_id)
                    .and_then(|chat| chat.title.clone())
                    .or_else(|| {
                        message
                            .from
                            .as_ref()
                            .filter(|user| user.id == user_id)
                            .map(targets::full_name)
                    })
            })
            .unwrap_or_default();
        Self::resolve(db, bot, chat_id, title, user_id, &name)
            .await
            .with_group_username(source.and_then(|message| message.chat.username.as_deref()))
    }

    /// Only for rendering, after any enforcement. Delayed cards may no longer have the update.
    pub(crate) async fn resolve(db: &Db, bot: &Bot, chat_id: i64, title: &str, user_id: i64, name: &str) -> Self {
        let mut target = Self::new(chat_id, title, user_id, name);
        if !target.title.is_empty() && !target.name.is_empty() {
            return target;
        }
        if let Ok((title, name)) = db.card_names(chat_id, user_id).await {
            if target.title.is_empty() {
                target.title = clean_name(&title, chat_id);
            }
            if target.name.is_empty() {
                target.name = clean_name(&name, user_id);
            }
        }
        // Neither lookup supplies authorization or a moderation decision.
        tokio::join!(
            async {
                if target.title.is_empty() {
                    (target.title, target.group_username) = telegram_title(bot, chat_id).await;
                }
            },
            async {
                if !target.name.is_empty() {
                    return;
                }
                if user_id < 0 {
                    target.name = telegram_title(bot, user_id).await.0;
                } else if user_id > 0
                    && let Ok(Ok(member)) =
                        tokio::time::timeout(LOOKUP_TIMEOUT, bot.get_chat_member(chat_id, user_id)).await
                    && member.user.id == user_id
                {
                    target.name = clean_name(&targets::full_name(&member.user), user_id);
                }
            }
        );
        target
    }

    pub(super) async fn resolve_chat(db: &Db, bot: &Bot, chat_id: i64) -> (String, Option<String>) {
        let identity = Self::resolve(db, bot, chat_id, "", 0, "").await;
        (identity.chat_plain(), identity.group_username)
    }
}

async fn telegram_title(bot: &Bot, id: i64) -> (String, Option<String>) {
    if let Ok(Ok(chat)) = tokio::time::timeout(LOOKUP_TIMEOUT, bot.get_chat(id)).await
        && chat.id == id
    {
        return (clean_name(chat.title.as_deref().unwrap_or_default(), id), chat.username);
    }
    (String::new(), None)
}

/// A navigation link must never grant access. Do not use a private invite or invent a post ID.
pub(super) fn group_url(chat_id: i64, username: Option<&str>, post: Option<i64>) -> Option<String> {
    // Bot API dialog IDs include an offset for supergroups. Web K uses signed MTProto peer IDs.
    let peer = match chat_id {
        -1_997_852_516_352..=-1_000_000_000_001 => chat_id + 1_000_000_000_000,
        -999_999_999_999..=-1 => chat_id,
        _ => return None,
    };
    if let Some(handle) = username.filter(|s| {
        (1..=32).contains(&s.len())
            && s.as_bytes()[0].is_ascii_alphabetic()
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    }) {
        return Some(format!("https://t.me/{handle}"));
    }
    if peer != chat_id
        && let Some(id) = post.filter(|id| *id > 0)
    {
        return Some(format!("https://t.me/c/{}/{id}", -peer));
    }
    Some(format!("https://web.telegram.org/k/#{peer}"))
}

/// Keep untrusted names on one line. Defang contact details before adding Telegram markup.
pub(super) fn clean_name(raw: &str, id: i64) -> String {
    let mut label = String::new();
    let mut space = false;
    for c in raw.chars() {
        if c.is_whitespace() {
            space = !label.is_empty();
            continue;
        }
        if c.is_control()
            || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
        {
            continue;
        }
        if space {
            label.push(' ');
            space = false;
        }
        label.push(match c {
            '@' => '＠',
            '.' => '．',
            ':' => '：',
            _ => c,
        });
        // At most three UTF-8 bytes per UTF-16 code unit.
        if label.len() > 3 * 80 {
            break;
        }
    }
    if label.parse::<i64>().ok() == Some(id) {
        return String::new();
    }
    if label.encode_utf16().count() > 80 {
        label.truncate(texts::utf16_prefix(&label, 79).len());
        label.push('…');
    }
    label
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::tg::testing::FakeTelegram;

    #[test]
    fn group_links_use_public_handles_or_real_posts_and_never_grant_membership() {
        const CHAT: i64 = -1001234567890;
        assert_eq!(
            group_url(CHAT, Some("example_group"), Some(12)).as_deref(),
            Some("https://t.me/example_group")
        );
        assert_eq!(
            group_url(CHAT, None, Some(12)).as_deref(),
            Some("https://t.me/c/1234567890/12")
        );
        for handle in [
            None,
            Some(""),
            Some("+Example"),
            Some("joinchat/example"),
            Some("x?start=1"),
            Some("bad\"name"),
        ] {
            assert_eq!(
                group_url(CHAT, handle, None).as_deref(),
                Some("https://web.telegram.org/k/#-1234567890")
            );
        }
        assert_eq!(
            group_url(-42, None, Some(12)).as_deref(),
            Some("https://web.telegram.org/k/#-42")
        );
        assert_eq!(
            group_url(-1_000_000_000_001, None, Some(0)).as_deref(),
            Some("https://web.telegram.org/k/#-1")
        );
        for invalid in [0, 42, i64::MIN, -1_000_000_000_000, -2_000_000_000_001] {
            assert!(group_url(invalid, Some("example_group"), Some(1)).is_none());
        }
    }

    #[test]
    fn card_identity_keeps_names_on_one_line_and_does_not_activate_contact_links() {
        let target = CardIdentity::new(
            -100111,
            "\n A\u{202e}\t &  B\u{2069} ",
            42,
            "\u{200b}Alice\rt.me/abc @alice",
        );
        assert_eq!(target.chat_plain(), "A & B（-100111）");
        assert_eq!(target.user_plain(), "Alice t．me/abc ＠alice（42）");
        assert_eq!(clean_name("42", 42), "");
        let long = clean_name(&"📚".repeat(90), 42);
        assert!(long.ends_with('…') && long.encode_utf16().count() <= 80);
    }

    #[tokio::test]
    async fn a_callback_chat_or_unrelated_telegram_response_cannot_relabel_a_case() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        let db = Db::open(":memory:").await.unwrap();
        let other = Message::from_raw(json!({
            "chat":{"id":-100222,"title":"Other Group"},
            "from":{"id":42,"first_name":"Other Name"}
        }));
        api.push_result("getChat", Ok(json!({"id":-100222,"title":"Other Group"})));
        api.push_result("getChatMember", Ok(json!({"user":{"id":7,"first_name":"Moderator"}})));
        let target = CardIdentity::from_message(&db, &bot, -100111, 42, Some(&other)).await;
        assert_eq!(target.chat_plain(), "未知群組（-100111）");
        assert_eq!(target.user_plain(), "未知成員（42）");
        assert_eq!(api.calls().len(), 2);
    }

    #[tokio::test]
    async fn complete_event_and_stored_names_both_avoid_extra_telegram_requests() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        let db = Db::open(":memory:").await.unwrap();
        db.note_chat(-100111, "Example Group", 1).await.unwrap();
        db.record_seen(-100111, 42, None, "Old Name", 1).await.unwrap();
        let post = Message::from_raw(json!({
            "chat":{"id":-100111,"title":"Current Group"},
            "from":{"id":42,"first_name":"Alice","last_name":"Chen"}
        }));
        let target = CardIdentity::from_message(&db, &bot, -100111, 42, Some(&post)).await;
        assert_eq!(target.chat_plain(), "Current Group（-100111）");
        assert_eq!(target.user_plain(), "Alice Chen（42）");
        let delayed = CardIdentity::from_message(&db, &bot, -100111, 42, None).await;
        assert_eq!(delayed.chat_plain(), "Example Group（-100111）");
        assert_eq!(delayed.user_plain(), "Old Name（42）");
        assert!(api.calls().is_empty());
    }
}
