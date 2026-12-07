//! Bounded profile evidence for standalone, sender-authored profile invitations.

use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout};

use crate::model::Authored;
use crate::spam::{self, DestKind, normalization::normalize, profile_pointer::matches_profile_pointer_invitation};
use crate::tg::Bot;
use crate::tg::types::{Chat, Message, User};

const MAX_IN_FLIGHT: usize = 2;
const MAX_STARTS: usize = 8;
const START_WINDOW: Duration = Duration::from_secs(60);
const LOOKUP_TIMEOUT: Duration = Duration::from_millis(750);

static EXTERNAL_ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?:@?[\p{L}\p{N}\p{M}!#$%&'*+^_`{|}~.-]+|"[^"\r\n]+")@"#,
        r"(?:(?:[\p{L}\p{N}][\p{L}\p{N}\p{M}-]*[.。．｡])+[\p{L}][\p{L}\p{N}\p{M}-]*",
        r"|\[(?i:ipv6:)?[0-9a-fA-F.:]+\])",
    ))
    .expect("profile email and federated address regex")
});

pub(crate) fn eligible_sender<'a>(message: &'a Message, authored: &Authored) -> Option<&'a User> {
    let sender = message.from.as_ref()?;
    let (text, entities) = match (message.text.as_deref(), message.caption.as_deref()) {
        (Some(text), None) => (text, &message.entities),
        (None, Some(caption)) => (caption, &message.caption_entities),
        _ => return None,
    };
    if sender.id <= 0
        || sender.is_bot
        || sender.raw["is_bot"].as_bool() != Some(false)
        || message.sender_chat.is_some()
        || message.is_automatic_forward
        || message.is_service()
        || text != authored.text
        || authored.forwarded
        || authored.via_bot.is_some()
        || authored.carrier.is_some()
        || authored.has_rich_message
        || authored.from_rich_message
        || authored.quote_text.is_some()
        || authored.external_reply_text.is_some()
        || !authored.button_urls.is_empty()
        // Extracted text can be absent even when Telegram supplied the metadata.
        || [
            "sender_chat",
            "sender_business_bot",
            "forward_origin",
            "forward_from",
            "forward_from_chat",
            "forward_sender_name",
            "forward_date",
            "via_bot",
            "contact",
            "poll",
            "venue",
            "rich_message",
            "quote",
            "external_reply",
            "reply_markup",
        ]
        .iter()
        .any(|key| !message.raw[*key].is_null())
        || entities.iter().chain(&authored.entities).any(|entity| {
            !matches!(entity.kind.as_str(), "bold" | "italic" | "underline" | "strikethrough")
        })
    {
        return None;
    }
    matches_profile_pointer_invitation(&normalize(text)).then_some(sender)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileCandidateSource {
    Bio,
    PersonalChannel(i64),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ProfileCandidate {
    /// Public Telegram username, lowercased and without `@`.
    pub(crate) handle: String,
    pub(crate) source: ProfileCandidateSource,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ProfileEvidence {
    pub(crate) is_premium: bool,
    /// `None` if no valid private profile was available.
    pub(crate) bio_has_destination: Option<bool>,
    pub(crate) candidate: Option<ProfileCandidate>,
}

impl ProfileEvidence {
    fn unavailable(sender: &User) -> Self {
        Self {
            is_premium: sender.is_premium,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ProfileLookup {
    in_flight: Arc<Semaphore>,
    starts: Arc<Mutex<VecDeque<Instant>>>,
}

impl Default for ProfileLookup {
    fn default() -> Self {
        Self {
            in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            starts: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STARTS))),
        }
    }
}

impl ProfileLookup {
    pub(crate) async fn lookup(&self, bot: &Bot, sender: &User) -> ProfileEvidence {
        let Ok(permit) = Arc::clone(&self.in_flight).try_acquire_owned() else {
            return ProfileEvidence::unavailable(sender);
        };
        if !self.allow_start() {
            return ProfileEvidence::unavailable(sender);
        }
        let result = timeout(LOOKUP_TIMEOUT, bot.profile_chat(sender.id)).await;
        drop(permit);
        match result {
            Ok(Ok(profile)) => evidence(sender, &profile),
            _ => ProfileEvidence::unavailable(sender),
        }
    }

    fn allow_start(&self) -> bool {
        let Ok(mut starts) = self.starts.try_lock() else {
            return false;
        };
        let now = Instant::now();
        while starts
            .front()
            .is_some_and(|start| now.duration_since(*start) >= START_WINDOW)
        {
            starts.pop_front();
        }
        if starts.len() >= MAX_STARTS {
            return false;
        }
        starts.push_back(now);
        true
    }
}

fn evidence(sender: &User, profile: &Chat) -> ProfileEvidence {
    let mut evidence = ProfileEvidence::unavailable(sender);
    if profile.id != sender.id || profile.kind != "private" || (profile.bio.is_none() && !profile.raw["bio"].is_null())
    {
        return evidence;
    }

    let own = |handle: &str| {
        sender
            .username
            .as_deref()
            .into_iter()
            .chain(profile.username.as_deref())
            .chain(
                profile.raw["active_usernames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value.as_str()),
            )
            .any(|username| username.trim_start_matches('@').eq_ignore_ascii_case(handle))
    };
    let mut bio_destinations = profile
        .bio
        .as_ref()
        .map(|bio| {
            // Strip complete email and federated identities before the message scanner
            // can interpret either side of an '@' as a Telegram username.
            spam::prepare(&Authored {
                text: EXTERNAL_ADDRESS.replace_all(bio, " ").into_owned(),
                ..Authored::default()
            })
            .destinations
        })
        .unwrap_or_default();
    bio_destinations.retain(|destination| destination.kind != DestKind::Handle || !own(&destination.value));
    evidence.bio_has_destination = Some(!bio_destinations.is_empty());

    let channel = profile
        .personal_chat
        .as_deref()
        .filter(|channel| channel.kind == "channel" && channel.id < 0)
        .and_then(|channel| normalized_username(channel.username.as_deref()?).map(|handle| (channel.id, handle)))
        .filter(|(_, handle)| !own(handle));
    let mut bio_handles = bio_destinations
        .into_iter()
        .filter(|destination| destination.kind == DestKind::Handle)
        .map(|destination| destination.value);
    let first = bio_handles.next();
    if bio_handles.next().is_some() {
        return evidence;
    }
    evidence.candidate = match (first, channel) {
        (bio, Some((id, handle))) if bio.as_ref().is_none_or(|bio| bio == &handle) => Some(ProfileCandidate {
            handle,
            source: ProfileCandidateSource::PersonalChannel(id),
        }),
        (Some(handle), None) => Some(ProfileCandidate {
            handle,
            source: ProfileCandidateSource::Bio,
        }),
        _ => None,
    };
    evidence
}

fn normalized_username(username: &str) -> Option<String> {
    if !(4..=32).contains(&username.len()) || !username.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    username
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        .then(|| username.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tg::extract;

    const INVITATION: &str = "⬅️⬅️竹葉進裙，歡迎諮詢合作！";

    fn sender() -> User {
        User::from_raw(json!({"id":42,"is_bot":false,"is_premium":true,"username":"Update_Name"}))
    }

    #[test]
    fn eligibility_uses_message_source_and_metadata() {
        let common = json!({"from":sender().raw,"text":INVITATION});
        let eligible = |raw| {
            let message = Message::from_raw(raw);
            eligible_sender(&message, &extract::authored(&message.raw)).is_some()
        };
        assert!(eligible(common.clone()));
        assert!(eligible(json!({"from":sender().raw,"photo":[{}],"caption":INVITATION})));
        assert!(!eligible(json!({"from":{"id":42},"text":INVITATION})));
        assert!(!eligible(json!({"from":{"id":42,"is_bot":true},"text":INVITATION})));

        for key in [
            "quote",
            "external_reply",
            "via_bot",
            "forward_origin",
            "sender_chat",
            "poll",
            "rich_message",
        ] {
            let mut raw = common.clone();
            raw[key] = json!({});
            assert!(!eligible(raw), "{key}");
        }
        let mut quoted = common.clone();
        quoted["entities"] = json!([{"type":"blockquote","offset":0,"length":1}]);
        assert!(!eligible(quoted));
        let mut code = common;
        code["entities"] = json!([{"type":"code","offset":0,"length":1}]);
        assert!(!eligible(code));
    }

    #[test]
    fn keeps_one_public_handle_and_prefers_explicit_channel_linkage() {
        let mut raw = json!({
            "id":42,"type":"private","username":"Profile_Name","active_usernames":["Another_Name"],
            "bio":"@Update_Name @PROFILE_NAME @Another_Name @Public_Destination https://t.me/Public_Destination"
        });
        let candidate = |raw| evidence(&sender(), &Chat::from_raw(raw)).candidate.unwrap();
        assert_eq!(
            candidate(raw.clone()),
            ProfileCandidate {
                handle: "public_destination".into(),
                source: ProfileCandidateSource::Bio
            },
        );

        raw["personal_chat"] = json!({
            "id":-100456,"type":"channel","username":"Public_Destination","title":"Ignore @Unrelated_Name"
        });
        assert_eq!(
            candidate(raw.clone()).source,
            ProfileCandidateSource::PersonalChannel(-100456)
        );

        raw["bio"] = json!("Profile with no destination");
        let evidence = evidence(&sender(), &Chat::from_raw(raw));
        assert_eq!(evidence.bio_has_destination, Some(false));
        assert_eq!(evidence.candidate.unwrap().handle, "public_destination");
    }

    #[test]
    fn excludes_ambiguous_and_nontelegram_destinations() {
        for (bio, channel, bio_has_destination) in [
            ("@First_Name @Second_Name", json!(null), true),
            (
                "@First_Name",
                json!({"id":-100456,"type":"channel","username":"Second_Name"}),
                true,
            ),
            (
                "https://example.com/@Other_Name https://t.me/+ExampleInvite",
                json!(null),
                true,
            ),
            ("@Update_Name +886900000000 person@example.com", json!(null), false),
            (
                "",
                json!({"id":-100456,"type":"supergroup","username":"First_Name"}),
                false,
            ),
            ("", json!({"id":-100456,"type":"channel","title":"@First_Name"}), false),
            ("", json!({"id":0,"type":"channel","username":"First_Name"}), false),
            (
                "",
                json!({"id":-100456,"type":"channel","username":"First_Name.example"}),
                false,
            ),
        ] {
            let evidence = evidence(
                &sender(),
                &Chat::from_raw(json!({
                    "id":42,"type":"private","bio":bio,"personal_chat":channel
                })),
            );
            assert_eq!(evidence.bio_has_destination, Some(bio_has_destination), "{bio:?}");
            assert_eq!(evidence.candidate, None, "{bio:?}");
        }
    }

    #[test]
    fn ignores_email_and_federated_addresses_without_losing_real_destinations() {
        let profile = |bio| evidence(&sender(), &Chat::from_raw(json!({"id":42,"type":"private","bio":bio})));
        for bio in [
            "客服@example.com",
            "@alice@example.org",
            "聯絡 客服+support@例子.公司",
            "mailto:\"客服 支援\"@example.com",
            "@alice@[IPv6:2001:db8::1]",
        ] {
            let result = profile(bio);
            assert_eq!(result.bio_has_destination, Some(false), "{bio:?}");
            assert_eq!(result.candidate, None, "{bio:?}");
        }
        let web = profile("客服@example.com https://example.org/contact @alice@example.org");
        assert_eq!(web.bio_has_destination, Some(true));
        assert_eq!(web.candidate, None);
        for bio in [
            "客服@example.com @Public_Destination",
            "@alice@example.org https://t.me/Public_Destination",
        ] {
            let result = profile(bio);
            assert_eq!(result.bio_has_destination, Some(true), "{bio:?}");
            assert_eq!(result.candidate.unwrap().handle, "public_destination", "{bio:?}");
        }
    }

    #[test]
    fn invalid_or_wrong_profile_preserves_only_premium() {
        for profile in [
            json!({"id":41,"type":"private","bio":"@Other_Name"}),
            json!({"id":42,"type":"group","bio":"@Other_Name"}),
            json!({"id":42,"type":"private","bio":{"text":"@Other_Name"}}),
        ] {
            assert_eq!(
                evidence(&sender(), &Chat::from_raw(profile)),
                ProfileEvidence::unavailable(&sender())
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn request_start_budget_is_shared_and_expires() {
        let lookup = ProfileLookup::default();
        let clone = lookup.clone();
        for _ in 0..MAX_STARTS {
            assert!(lookup.allow_start());
        }
        tokio::time::advance(START_WINDOW - Duration::from_millis(1)).await;
        assert!(!clone.allow_start());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(clone.allow_start());
    }
}
