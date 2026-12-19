//! A short-lived, process-local source for reviewing a removed member's own posts.
//! Never reconstruct a post from a revision snapshot: it lacks provenance and protection flags.

use std::collections::{BTreeMap, BTreeSet};
use std::mem::size_of_val;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::time::Instant;

use crate::config::{LlmMode, LlmProvider, ModerationMode, Settings};
use crate::model::Authored;
use crate::moderation::is_teaching_command;
use crate::spam;
use crate::teaching::Scope;
use crate::tg::extract::{head_authored, utf16_slice};
use crate::tg::media::MediaRef;
use crate::tg::types::Message;

const WINDOW: i64 = 48 * 3600;
const PER_MEMBER: usize = 512;
const PER_CHAT: usize = 4096;
const TOTAL: usize = 8192;
const PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MAX_IDENTIFIER: usize = 1024;

pub(crate) fn enabled(settings: &Settings, chat: i64) -> bool {
    settings.llm_mode == LlmMode::Assist
        && settings.llm_provider == LlmProvider::Gemini
        && matches!(
            settings.moderation_mode_for(chat),
            ModerationMode::Confirmed | ModerationMode::Enforce
        )
        && Scope::source(settings, chat).is_some()
}

#[derive(Clone)]
pub(crate) struct Item {
    pub(crate) authored: Authored,
    pub(crate) file: Option<MediaRef>,
    pub(crate) message_id: i64,
    pub(crate) at: i64,
    pub(crate) explicit_reply: bool,
    // Telegram's edit_date has only second precision. Outstanding clones keep their version alive.
    version: Arc<()>,
}

impl Item {
    /// Classify only the initial post and its first timely edit. Never retain an extra copy of the text.
    fn has_promotion_or_route(&self) -> Option<bool> {
        let body = &self.authored;
        if body.has_media
            || !body.button_urls.is_empty()
            || body.text.trim_start().starts_with('/')
            || body
                .entities
                .iter()
                .any(|e| matches!(e.kind.as_str(), "code" | "pre" | "email" | "phone_number"))
        {
            return None;
        }
        let prepared = spam::prepare(body);
        if prepared.dense_len == 0 || spam::excluded_offer(&prepared) {
            return None;
        }
        Some(!prepared.destinations.is_empty() || spam::profile_ad_lexicon(&prepared.norm))
    }

    fn bytes(&self) -> usize {
        self.authored.text.len()
            + self
                .authored
                .entities
                .iter()
                .map(|e| size_of_val(e) + e.kind.len() + e.url.as_ref().map_or(0, String::len))
                .sum::<usize>()
            + self
                .authored
                .button_urls
                .iter()
                .map(|url| size_of_val(url) + url.len())
                .sum::<usize>()
            + if self.file.is_some() { 2 * MAX_IDENTIFIER } else { 0 }
    }
}

pub(crate) fn item(message: &Message) -> Option<Item> {
    let sender = message.from.as_ref()?;
    let raw = &message.raw;
    if message.chat.kind != "supergroup"
        || message.chat.id >= 0
        || message.message_id <= 0
        || message.date <= 0
        || message.edit_date.is_some_and(|edit| edit < message.date)
        || sender.id <= 0
        || sender.is_bot
        || sender.raw["is_bot"] != false
        || message.is_service()
        || message.is_automatic_forward
        || message.sender_chat.is_some()
        || message.text.is_some() && message.caption.is_some()
        || ["has_protected_content", "is_automatic_forward"]
            .iter()
            .any(|key| raw.get(*key).is_some_and(|v| v.as_bool() != Some(false)))
        || [
            "message",
            "edited_message",
            "sender_chat",
            "sender_business_bot",
            "via_bot",
            "forward_origin",
            "forward_from",
            "forward_from_chat",
            "forward_sender_name",
            "forward_date",
            "forward_from_message_id",
            "forward_signature",
            "quote",
            "external_reply",
            "rich_message",
            "contact",
            "location",
            "venue",
            "poll",
            "checklist",
            "paid_media",
            "invoice",
        ]
        .iter()
        .any(|field| !raw[*field].is_null())
    {
        return None;
    }
    let mut authored = head_authored(raw);
    let entities = if message.caption.is_some() {
        "caption_entities"
    } else {
        "entities"
    };
    if is_teaching_command(&authored.text)
        || raw
            .get(entities)
            .is_some_and(|value| value.as_array().is_none_or(|a| a.len() != authored.entities.len()))
        || authored.text.encode_utf16().count() > 4096
        || authored.button_urls.len() > 16
        || authored.entities.len() > 100
        || authored.entities.iter().any(|e| {
            matches!(
                e.kind.as_str(),
                "blockquote" | "expandable_blockquote" | "bot_command" | "text_mention"
            ) || e.length == 0
                || utf16_slice(&authored.text, e.offset, e.length).is_none()
        })
    {
        return None;
    }
    // Keep only routing and quotation boundaries. A text mention's nested user is private.
    authored.entities.retain_mut(|e| {
        e.user_id = None;
        if e.kind != "text_link" {
            e.url = None;
        }
        matches!(
            e.kind.as_str(),
            "text_link" | "url" | "mention" | "code" | "pre" | "email" | "phone_number"
        )
    });
    authored.entities.shrink_to_fit();
    let file = if authored.has_media {
        let photos = raw["photo"].as_array().into_iter().flatten();
        let attachments = ["video", "video_note", "audio", "voice", "animation", "document"];
        if photos
            .chain(attachments.iter().map(|key| &raw[*key]))
            .any(|attachment| {
                ["file_id", "file_unique_id"]
                    .iter()
                    .any(|key| attachment[*key].as_str().is_some_and(|id| id.len() > MAX_IDENTIFIER))
            })
        {
            return None;
        }
        Some(MediaRef::from_message(raw)?)
    } else {
        None
    };
    if authored.text.trim().is_empty() && authored.button_urls.is_empty() && file.is_none() {
        return None;
    }
    let item = Item {
        authored,
        file,
        message_id: message.message_id,
        at: message.edit_date.unwrap_or(message.date),
        explicit_reply: false,
        version: Arc::new(()),
    };
    (item.bytes() <= 16 * 1024).then_some(item)
}

type Key = (i64, i64, i64); // chat, user, message

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    // Only an original delivered through moderation can establish a transition.
    Original,
    PendingFromPlain,
    Rapid,
    Other,
}

struct Entry {
    date: i64,
    edit: Option<i64>,
    ambiguous: bool,
    transition: Edit,
    // A rejected edit must also supersede the previous version, including in an explicit reply.
    item: Option<Item>,
}

impl Entry {
    fn follows_plain_post(&self, message: &Message, now: i64) -> bool {
        let Some(at) = message.edit_date else { return false };
        self.date == message.date
            && (1..=60).contains(&at.saturating_sub(self.date))
            && at <= now
            && !self.ambiguous
            && match self.transition {
                Edit::Original => self.item.as_ref().and_then(Item::has_promotion_or_route) == Some(false),
                Edit::PendingFromPlain => self.edit == Some(at),
                Edit::Rapid | Edit::Other => false,
            }
    }
}

#[derive(Default)]
struct Store {
    entries: BTreeMap<Key, Entry>,
    oldest: BTreeSet<(i64, Key)>,
    bytes: usize,
    cleaning: bool,
}

impl Store {
    fn remove(&mut self, key: Key) {
        if let Some(entry) = self.entries.remove(&key) {
            self.oldest.remove(&(entry.date, key));
            self.bytes -= entry.item.as_ref().map_or(0, Item::bytes);
        }
    }

    fn prune(&mut self, now: i64) {
        while let Some(&(date, key)) = self.oldest.first()
            && (date < now.saturating_sub(WINDOW) || self.bytes > PAYLOAD_BYTES || self.entries.len() > TOTAL)
        {
            self.remove(key);
        }
    }

    fn insert(&mut self, key: Key, entry: Entry, now: i64) {
        if self
            .entries
            .get(&key)
            .is_some_and(|old| old.edit > entry.edit || old.ambiguous && old.edit == entry.edit)
        {
            return;
        }
        self.remove(key);
        self.bytes += entry.item.as_ref().map_or(0, Item::bytes);
        self.oldest.insert((entry.date, key));
        self.entries.insert(key, entry);
        let (chat, user, _) = key;
        for (first, last, limit) in [(user, user, PER_MEMBER), (0, i64::MAX, PER_CHAT)] {
            if self.entries.len() > limit {
                let range = (chat, first, 0)..=(chat, last, i64::MAX);
                if self.entries.range(range.clone()).nth(limit).is_some()
                    && let Some((&victim, _)) = self.entries.range(range).min_by_key(|(_, v)| v.date)
                {
                    self.remove(victim);
                }
            }
        }
        self.prune(now);
    }
}

#[derive(Clone, Default)]
pub(crate) struct History(Arc<Mutex<Store>>);

/// The database worker can recheck a sample without receiving its content or extending cache lifetime.
#[derive(Clone)]
pub(crate) struct Version {
    history: Weak<Mutex<Store>>,
    chat: i64,
    user: i64,
    pub(crate) message_id: i64,
    pub(crate) rapid_edit: bool,
    pub(crate) rapid_duplicate: Option<Box<Version>>,
    token: Arc<()>,
}

impl Version {
    pub(crate) fn belongs_to(&self, chat: i64, user: i64) -> bool {
        self.chat == chat && self.user == user
    }

    pub(crate) fn current(&self) -> bool {
        self.history.upgrade().is_some_and(|store| {
            store
                .lock()
                .expect("kick history poisoned")
                .entries
                .get(&(self.chat, self.user, self.message_id))
                .and_then(|entry| entry.item.as_ref())
                .is_some_and(|current| Arc::ptr_eq(&self.token, &current.version))
        })
    }
}

impl History {
    /// Invalidate before asynchronous gate/admin checks, even if they later skip moderation.
    pub(crate) fn invalidate_edit(&self, settings: &Settings, message: &Message, now: i64) {
        let chat = message.chat.id;
        if !enabled(settings, chat) {
            return;
        }
        let mut store = self.0.lock().expect("kick history poisoned");
        // An edit may arrive without usable sender metadata. Revoke by message ID regardless.
        let prior = store
            .entries
            .range((chat, 0, 0)..=(chat, i64::MAX, i64::MAX))
            .find(|((_, _, id), _)| *id == message.message_id);
        let sender = message.from.as_ref().map(|user| user.id);
        let Some(key) = prior.map(|(&key, _)| key).or_else(|| {
            sender
                .filter(|&user| user > 0)
                .map(|user| (chat, user, message.message_id))
        }) else {
            return;
        };
        // Two handlers for the same second can finish in either order. Discard that whole
        // second rather than allowing the first handler to restore a superseded version.
        let ambiguous = sender != Some(key.1)
            || message.edit_date.is_none()
            || prior.is_some_and(|(_, entry)| entry.edit == message.edit_date);
        let date = prior.map_or(message.date, |(_, entry)| entry.date);
        let edit = Some(message.edit_date.unwrap_or(now));
        let transition = if !ambiguous && prior.is_some_and(|(_, entry)| entry.follows_plain_post(message, now)) {
            Edit::PendingFromPlain
        } else {
            Edit::Other
        };
        self.record(
            &mut store,
            key,
            Entry {
                date,
                edit,
                ambiguous,
                transition,
                item: None,
            },
            now,
        );
    }

    pub(crate) fn observe(&self, settings: &Settings, message: &Message, now: i64) {
        if !enabled(settings, message.chat.id) {
            return;
        }
        let Some(sender) = message.from.as_ref().filter(|u| u.id > 0) else {
            return;
        };
        let candidate =
            item(message).filter(|sample| sample.file.is_none() || settings.llm_media_enabled_for(message.chat.id));
        let mut store = self.0.lock().expect("kick history poisoned");
        let key = (message.chat.id, sender.id, message.message_id);
        let transition = if message.edit_date.is_none() {
            Edit::Original
        } else if store
            .entries
            .get(&key)
            .is_some_and(|prior| prior.follows_plain_post(message, now))
            && candidate.as_ref().and_then(Item::has_promotion_or_route) == Some(true)
        {
            Edit::Rapid
        } else {
            Edit::Other
        };
        self.record(
            &mut store,
            key,
            Entry {
                date: message.date,
                edit: message.edit_date,
                ambiguous: false,
                transition,
                item: candidate,
            },
            now,
        );
    }

    fn record(&self, store: &mut Store, key: Key, entry: Entry, now: i64) {
        if key.2 <= 0 {
            return;
        }
        let date = entry.date;
        if date <= 0 || date < now.saturating_sub(WINDOW) || date > now {
            store.remove(key);
            return;
        }
        store.insert(key, entry, now);
        if !store.cleaning {
            store.cleaning = true;
            let weak = Arc::downgrade(&self.0);
            let start = Instant::now();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    let Some(history) = weak.upgrade() else { break };
                    let mut store = history.lock().expect("kick history poisoned");
                    store.prune(now.saturating_add(start.elapsed().as_secs() as i64));
                    if store.entries.is_empty() {
                        store.cleaning = false;
                        break;
                    }
                }
            });
        }
    }

    pub(crate) fn recent(&self, chat: i64, user: i64, at: i64) -> Vec<Item> {
        let store = self.0.lock().expect("kick history poisoned");
        store
            .entries
            .range((chat, user, 0)..=(chat, user, i64::MAX))
            .filter(|(_, entry)| entry.date >= at.saturating_sub(WINDOW))
            .filter_map(|(_, entry)| entry.item.as_ref())
            .filter(|sample| sample.at <= at)
            .cloned()
            .collect()
    }

    pub(crate) fn version(&self, chat: i64, user: i64, item: &Item) -> Version {
        let rapid_edit = self
            .0
            .lock()
            .expect("kick history poisoned")
            .entries
            .get(&(chat, user, item.message_id))
            .is_some_and(|entry| {
                entry.transition == Edit::Rapid
                    && entry
                        .item
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(&current.version, &item.version))
            });
        Version {
            history: Arc::downgrade(&self.0),
            chat,
            user,
            message_id: item.message_id,
            rapid_edit,
            rapid_duplicate: None,
            token: Arc::clone(&item.version),
        }
    }

    pub(crate) fn reply(&self, settings: &Settings, message: &Message, at: i64) -> Option<Item> {
        let sample = item(message)?;
        if !enabled(settings, message.chat.id)
            || sample.file.is_some() && !settings.llm_media_enabled_for(message.chat.id)
            || message.date < at.saturating_sub(WINDOW)
            || sample.at > at
        {
            return None;
        }
        let key = (message.chat.id, message.from.as_ref()?.id, message.message_id);
        let mut store = self.0.lock().expect("kick history poisoned");
        let mut selected = match store.entries.get(&key) {
            Some(entry) if entry.date != message.date => None,
            Some(entry) if entry.edit > message.edit_date => None,
            Some(entry) if entry.edit == message.edit_date => entry
                .item
                .as_ref()
                .filter(|cached| {
                    cached.authored == sample.authored
                        && cached.file.as_ref().map(MediaRef::identity) == sample.file.as_ref().map(MediaRef::identity)
                })
                .cloned(),
            _ => {
                self.record(
                    &mut store,
                    key,
                    Entry {
                        date: message.date,
                        edit: message.edit_date,
                        ambiguous: false,
                        transition: Edit::Other,
                        item: Some(sample),
                    },
                    at,
                );
                store.entries.get(&key)?.item.clone()
            }
        }?;
        // The explicit selection belongs only to this removal, never to future jobs.
        selected.explicit_reply = true;
        Some(selected)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const CHAT: i64 = -100111;
    const USER: i64 = 42;
    const NOW: i64 = 500_000;

    fn settings() -> Settings {
        Settings::from_pairs([
            ("BOT_TOKEN", "test-token"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("CAP_ADMIN_KEY", "test-key"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222,-100333"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
            ("MODERATION_MODE", "confirmed"),
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
            ("ACCOUNT_SCAN", "false"),
        ])
        .unwrap()
    }

    fn message(extra: Value) -> Message {
        let mut raw = json!({
            "message_id": 1, "date": NOW - 10, "text": "ordinary chat",
            "from": {"id": USER, "is_bot": false}, "chat": {"id": CHAT, "type": "supergroup"}
        });
        raw.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        Message::from_raw(raw)
    }

    #[test]
    fn scope_and_assist_are_required_even_without_account_scanning() {
        let mut config = settings();
        assert!(!config.account_scan);
        assert!(enabled(&config, CHAT));
        assert!(!enabled(&config, -100333));
        for mode in [ModerationMode::Shadow, ModerationMode::Off, ModerationMode::Enforce] {
            config.moderation_mode = mode;
            assert_eq!(enabled(&config, CHAT), mode == ModerationMode::Enforce);
        }
        config.llm_provider = LlmProvider::OpenAi;
        assert!(!enabled(&config, CHAT));
        config.llm_provider = LlmProvider::Gemini;
        config.llm_mode = LlmMode::Shadow;
        assert!(!enabled(&config, CHAT));
        config.llm_mode = LlmMode::Assist;
        config.shared_confirmation_groups.clear();
        assert!(!enabled(&config, CHAT));
    }

    #[test]
    fn only_the_senders_own_content_and_targets_survive() {
        let sample = item(&message(json!({
            "reply_to_message": {"text": "somebody else's text", "photo": [{}]},
            "entities": [{"type": "text_link", "offset": 0, "length": 8, "url": "https://example.com",
                          "user": {"id": 99}}],
            "reply_markup": {"inline_keyboard": [[{"url": "https://example.org"}]]}
        })))
        .unwrap();
        assert_eq!(sample.authored.text, "ordinary chat");
        assert_eq!(sample.authored.entities[0].url.as_deref(), Some("https://example.com"));
        assert_eq!(sample.authored.entities[0].user_id, None);
        assert_eq!(sample.authored.button_urls, ["https://example.org"]);
        assert!(sample.file.is_none());
        for extra in [
            json!({"from":{"id": USER, "is_bot": true}}),
            json!({"from":{"id": USER}}),
            json!({"sender_chat":{}}),
            json!({"via_bot":{}}),
            json!({"sender_business_bot":{}}),
            json!({"forward_origin":{}}),
            json!({"forward_date": NOW}),
            json!({"is_automatic_forward":true}),
            json!({"has_protected_content":true}),
            json!({"has_protected_content":"false"}),
            json!({"quote":{}}),
            json!({"external_reply":{}}),
            json!({"contact":{}}),
            json!({"venue":{}}),
            json!({"poll":{}}),
            json!({"rich_message":{}}),
            json!({"text":"/Teach@example_bot example"}),
            json!({"text":"a".repeat(4097)}),
            json!({"entities":[{"type":"blockquote","length":1,"offset":0}]}),
            json!({"entities":[{"type":"text_link","length":1,"offset":100}]}),
            json!({"reply_markup":{"inline_keyboard":[[{"url":"a".repeat(16 * 1024)}]]}}),
            json!({"photo":[{"file_id":"a".repeat(MAX_IDENTIFIER + 1),"file_unique_id":"id"}]}),
        ] {
            assert!(item(&message(extra.clone())).is_none(), "{extra}");
        }
    }

    #[tokio::test]
    async fn no_judge_does_not_capture_text_or_attachments() {
        let mut config = settings();
        config.llm_media_chats.insert(CHAT);
        let db = crate::db::Db::open(":memory:").await.unwrap();
        let moderation = crate::moderation::Moderation::new(db, Arc::new(config));
        for post in [
            message(json!({})),
            message(json!({
                "message_id": 2, "text": null, "photo":[{"file_id":"id","file_unique_id":"unique"}]
            })),
        ] {
            moderation.observe(&post, "gate_bot", NOW).await.unwrap();
        }
        assert!(moderation.kick_history.0.lock().unwrap().entries.is_empty());
    }

    #[tokio::test]
    async fn media_is_opt_in_and_edits_replace_or_invalidate_even_with_identical_text() {
        let mut config = settings();
        let history = History::default();
        let post = message(json!({
            "text": null, "caption":"ordinary caption",
            "photo":[{"file_id":"id","file_unique_id":"unique"}]
        }));
        assert!(history.reply(&config, &post, NOW).is_none());
        history.observe(&config, &post, NOW);
        assert!(history.recent(CHAT, USER, NOW).is_empty());
        config.llm_media_chats.insert(CHAT);
        history.observe(&config, &post, NOW);
        assert_eq!(
            history.recent(CHAT, USER, NOW)[0].file.as_ref().unwrap().identity(),
            "unique"
        );
        let edit = message(json!({"edit_date": NOW - 2, "text":"ordinary caption"}));
        history.invalidate_edit(&config, &edit, NOW);
        assert!(history.reply(&config, &post, NOW).is_none());
        history.observe(&config, &edit, NOW);
        history.observe(&config, &post, NOW);
        assert!(history.recent(CHAT, USER, NOW)[0].file.is_none());
        assert!(history.reply(&config, &edit, NOW).is_some());
        assert!(history.recent(CHAT, USER, NOW - 3).is_empty());
        let protected = message(json!({"edit_date": NOW, "text":"ordinary caption", "has_protected_content": true}));
        history.invalidate_edit(&config, &protected, NOW);
        history.observe(&config, &protected, NOW);
        history.observe(&config, &edit, NOW);
        assert!(history.recent(CHAT, USER, NOW).is_empty());
        assert!(history.reply(&config, &edit, NOW).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn scopes_by_sender_and_original_date_and_expires_while_idle() {
        let config = settings();
        let history = History::default();
        let post = message(json!({"date": NOW - WINDOW, "edit_date": NOW}));
        history.observe(&config, &post, NOW);
        assert_eq!(history.recent(CHAT, USER, NOW).len(), 1);
        assert!(history.recent(CHAT, USER + 1, NOW).is_empty());
        assert!(history.recent(-100222, USER, NOW).is_empty());
        assert!(history.recent(CHAT, USER, NOW + 1).is_empty());
        assert!(history.reply(&config, &post, NOW + 1).is_none());
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        assert!(history.0.lock().unwrap().entries.is_empty());
    }

    #[tokio::test]
    async fn a_pending_review_loses_its_version_on_same_second_edit_or_eviction() {
        let config = settings();
        let history = History::default();
        let original = message(json!({}));
        let first = history.reply(&config, &original, NOW).unwrap();
        let version = history.version(CHAT, USER, &first);
        assert!(version.current());
        assert!(!history.version(CHAT, USER + 1, &first).current());
        assert!(!history.version(-100222, USER, &first).current());
        let replacement = message(json!({"edit_date": NOW, "text":"replacement"}));
        history.invalidate_edit(&config, &replacement, NOW);
        assert!(!version.current());
        history.observe(&config, &replacement, NOW);
        let second = history.recent(CHAT, USER, NOW).pop().unwrap();
        let next = history.version(CHAT, USER, &second);
        assert!(next.current());
        assert!(!version.current());
        history.0.lock().unwrap().remove((CHAT, USER, 1));
        history.observe(&config, &replacement, NOW);
        assert!(!next.current());
        let protected = message(json!({"edit_date": NOW, "has_protected_content": true}));
        history.invalidate_edit(&config, &protected, NOW);
        history.observe(&config, &replacement, NOW);
        assert!(history.recent(CHAT, USER, NOW).is_empty());
        assert!(history.reply(&config, &original, NOW).is_none());
        let fresh = history.reply(&config, &message(json!({"message_id": 2})), NOW).unwrap();
        let live = history.version(CHAT, USER, &fresh);
        assert!(live.current());
        drop(history);
        assert!(!live.current());
    }

    #[tokio::test]
    async fn rapid_edits_need_a_real_plain_original_and_a_timely_change() {
        let config = settings();
        let pitch = "出售 API key，請聯絡 @example_seller";
        for (first, change, delay, expected) in [
            ("大家好", pitch, 1, true),
            ("大家好", pitch, 60, true),
            ("大家好", pitch, 61, false),
            ("大家好", pitch, 0, false),
            ("大家好", "大家早安", 1, false),
            ("@example_shop", pitch, 1, false),
            ("出售手機", pitch, 1, false),
            ("/help", pitch, 1, false),
        ] {
            let history = History::default();
            let original = message(json!({"date":NOW, "text":first}));
            let edit = message(json!({"date":NOW, "edit_date":NOW + delay, "text":change}));
            history.observe(&config, &original, NOW);
            history.invalidate_edit(&config, &edit, NOW + delay);
            assert!(history.recent(CHAT, USER, NOW + delay).is_empty());
            history.observe(&config, &edit, NOW + delay);
            let sample = history.recent(CHAT, USER, NOW + delay).pop().unwrap();
            let version = history.version(CHAT, USER, &sample);
            assert!(version.current());
            assert_eq!(version.rapid_edit, expected, "{first} -> {change} at {delay}");
            let selected = history.reply(&config, &edit, NOW + delay).unwrap();
            assert!(selected.explicit_reply && !sample.explicit_reply);
            assert_eq!(history.version(CHAT, USER, &selected).rapid_edit, expected);
            assert!(!history.recent(CHAT, USER, NOW + delay)[0].explicit_reply);
            assert!(history.reply(&config, &original, NOW + delay).is_none());
            let newer = message(json!({"date":NOW, "edit_date":NOW + delay + 1, "text":"版本已更新"}));
            history.invalidate_edit(&config, &newer, NOW + delay + 1);
            assert!(!version.current());
            assert!(!history.version(CHAT, USER, &sample).rapid_edit);
        }
    }

    #[tokio::test]
    async fn a_reply_alone_or_out_of_order_updates_cannot_establish_a_rapid_edit() {
        let config = settings();
        let history = History::default();
        let first = message(json!({}));
        let sale = message(json!({"edit_date":NOW, "text":"出售會員 @example_shop"}));
        let selected = history.reply(&config, &first, NOW).unwrap();
        assert!(selected.explicit_reply);
        let conflicting = message(json!({"text":"a different post"}));
        assert!(history.reply(&config, &conflicting, NOW).is_none());
        history.invalidate_edit(&config, &sale, NOW);
        history.observe(&config, &sale, NOW);
        history.observe(&config, &first, NOW);
        let latest = history.recent(CHAT, USER, NOW).pop().unwrap();
        assert_eq!(latest.authored.text, sale.text.unwrap());
        assert!(!history.version(CHAT, USER, &latest).rapid_edit);

        let history = History::default();
        let older = message(json!({"edit_date":NOW - 1, "text":"出售會員 @example_store"}));
        let newer = message(json!({"edit_date":NOW, "text":"出售會員 @example_shop"}));
        history.observe(&config, &first, NOW - 10);
        history.invalidate_edit(&config, &older, NOW);
        history.invalidate_edit(&config, &newer, NOW);
        history.observe(&config, &newer, NOW);
        history.observe(&config, &older, NOW);
        let latest = history.recent(CHAT, USER, NOW).pop().unwrap();
        assert_eq!(latest.at, NOW);
        assert!(!history.version(CHAT, USER, &latest).rapid_edit);
        history.invalidate_edit(&config, &newer, NOW);
        history.observe(&config, &newer, NOW);
        assert!(history.recent(CHAT, USER, NOW).is_empty());
        assert!(history.reply(&config, &newer, NOW).is_none());
    }

    #[tokio::test]
    async fn keeps_clean_posts_beyond_the_delete_limit_but_bounds_each_member() {
        let config = settings();
        let history = History::default();
        for id in 1..=PER_MEMBER + 1 {
            let post = message(json!({"message_id":id}));
            history.observe(&config, &post, NOW);
        }
        let items = history.recent(CHAT, USER, NOW);
        assert_eq!(items.len(), PER_MEMBER);
        assert!(
            items
                .iter()
                .all(|item| item.message_id > 1 && item.authored.text == "ordinary chat")
        );
    }
}
