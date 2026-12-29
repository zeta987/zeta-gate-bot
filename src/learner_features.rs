//! Aggregate-only learner observations. Profile lookups use a separate, bounded worker.

mod control;
pub(crate) mod emoji;
pub(crate) mod name;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use hmac::{Hmac, Mac};
use regex::Regex;
use sha2::Sha256;
use tokio::sync::{Notify, oneshot};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use unicode_normalization::UnicodeNormalization;
use unicode_properties::UnicodeEmoji;
use unicode_segmentation::UnicodeSegmentation;

use crate::clock::Clock;
use crate::config::{ModerationMode, Settings};
use crate::db::Db;
use crate::db::join_rules::JoinSnapshot;
use crate::db::learner_features::ProfileClaim;
use crate::gate::verifier::Verifier;
use crate::model::Authored;
use crate::spam::{self, learned::canonical};
use crate::tg::types::{Chat, User, UserProfilePhotos};
use crate::tg::{Bot, TgError};

pub(crate) const REPLY: u8 = 1;
pub(crate) const QUOTE: u8 = 2;
pub(crate) const EXTERNAL_REPLY: u8 = 4;
pub(crate) const CARRIER: u8 = 8;
pub(crate) const POINTER: u8 = 16;
pub(crate) const EMOJI_TAIL: u8 = 32;

pub(crate) const HAS_BIO: u8 = 1;
pub(crate) const BIO_DEST: u8 = 2;
pub(crate) const BIO_AD: u8 = 4;
pub(crate) const HAS_CHANNEL: u8 = 1;
pub(crate) const CHANNEL_DEST: u8 = 2;
pub(crate) const DAY: i64 = 86_400;
const QUEUE_CAPACITY: usize = 256;

pub(crate) struct Identity {
    pub script: &'static str,
    pub name_kind: &'static str,
    /// Transient only. Empty means a known name without emoji, None an incomplete identity.
    pub name_emoji: Option<String>,
    pub styled: bool,
    pub username: bool,
    pub premium: bool,
}

impl Identity {
    pub(crate) fn join_snapshot(&self) -> crate::join_rules::JoinIdentity<'static> {
        crate::join_rules::JoinIdentity {
            premium: Some(self.premium),
            script: Some(self.script),
            name_kind: Some(self.name_kind),
            styled: Some(self.styled),
            username: Some(self.username),
        }
    }
}

impl From<&User> for Identity {
    fn from(user: &User) -> Self {
        static LATIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{Latin}$").unwrap());
        static CJK: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}\p{Bopomofo}]$").unwrap());
        let mut latin = false;
        let mut cjk = false;
        let mut other = false;
        let mut styled = false;
        let mut emoji = false;
        for ch in user
            .first_name
            .chars()
            .chain(user.last_name.as_deref().unwrap_or_default().chars())
        {
            let mut buf = [0; 4];
            let letter: &str = ch.encode_utf8(&mut buf);
            let normalized: String = letter.nfkc().collect();
            let folds_to_latin = normalized.chars().all(|c| {
                let mut buf = [0; 4];
                c.is_alphabetic() && LATIN.is_match(c.encode_utf8(&mut buf))
            });
            if letter != normalized && folds_to_latin {
                styled = true;
                latin = true;
            } else if LATIN.is_match(letter) {
                latin = true;
            } else if CJK.is_match(letter) {
                cjk = true;
            } else if ch.is_alphabetic() {
                other = true;
            }
            emoji |= !ch.is_ascii() && ch.is_emoji_char();
        }
        let script = match (latin, cjk, other, styled, emoji) {
            (true, false, false, true, _) => "styled_latin",
            (true, false, false, false, _) => "latin_only",
            (false, true, false, _, _) => "cjk",
            (false, false, false, _, true) => "emoji_only",
            (false, false, _, _, _) => "unknown",
            _ => "mixed",
        };
        Self {
            script,
            name_kind: match &user.last_name {
                Some(last) => name::classify(&format!("{} {last}", user.first_name)),
                None => name::classify(&user.first_name),
            },
            name_emoji: emoji::observed_name(user),
            styled,
            username: user.username.as_ref().is_some_and(|u| !u.is_empty()),
            premium: user.is_premium,
        }
    }
}

pub(crate) struct Behaviour {
    pub post_at: i64,
    /// Daily control activity only. None provides neither evidence nor a veto.
    pub control_post: Option<bool>,
    /// Whether this revision actually earned the existing clean-message credit.
    pub credited: bool,
    pub edit_age: Option<i64>,
    pub flags: u8,
    pub pointer: bool,
    pub flagged: bool,
    pub silent: bool,
}

pub(crate) fn profile_pointer(text: &str) -> bool {
    static PHRASES: LazyLock<Vec<String>> = LazyLock::new(|| {
        ["看我主頁", "主頁進群", "看簡介", "本號不私信", "不私聊"]
            .map(canonical)
            .to_vec()
    });
    const ARROWS: [char; 10] = ['↑', '⬆', '↖', '⇧', '⤴', '👆', '☝', '⬅', '←', '👈'];
    let view = canonical(text);
    (text.contains(['⬅', '←', '⇐', '⟸'])
        && crate::spam::profile_pointer::matches_profile_pointer_invitation(&spam::normalization::normalize(text)))
        || PHRASES.iter().any(|phrase| view.contains(phrase))
        || (text.chars().any(|ch| ARROWS.contains(&ch))
            && (view.contains("主页")
                || view.contains("简介")
                || text
                    .trim()
                    .chars()
                    .all(|ch| ARROWS.contains(&ch) || ch.is_whitespace() || ch == '\u{fe0f}')))
}

pub(crate) fn emoji_tail(text: &str) -> bool {
    text.chars().take(31).count() <= 30
        && text
            .trim_end()
            .graphemes(true)
            .rev()
            .take(2)
            .filter(|g| g.chars().any(|c| !c.is_ascii() && c.is_emoji_char()) || g.ends_with('\u{20e3}'))
            .count()
            == 2
}

pub(crate) struct Bio {
    pub flags: u8,
    pub hmac: Option<String>,
}

#[derive(Default)]
pub(crate) struct Profile {
    pub identity: Option<Identity>,
    pub status_rule: Option<i64>,
    pub bio: Option<Bio>,
    pub channel_flags: Option<u8>,
    pub confirmed: Option<bool>,
    pub confirmed_signal: bool,
    pub photo_bucket: Option<&'static str>,
    pub avatar: Option<String>,
    pub destinations: Option<String>,
    pub complete: bool,
}

pub(crate) enum Event {
    Join {
        identity: Identity,
        admin: bool,
    },
    Request {
        identity: Identity,
        bio: Option<Bio>,
    },
    Role(bool),
    Refresh {
        identity: Identity,
        profile: Option<Profile>,
    },
    Verified,
    Post {
        identity: Identity,
        behaviour: Behaviour,
    },
    Leave {
        kind: &'static str,
        detail: &'static str,
        admin: bool,
    },
    Action {
        freeze: bool,
    },
    NativeBotBan,
    Legit,
    NotAd,
    Outcome(&'static str),
    Reverse {
        min_age: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LookupKind {
    Join,
    FirstPost,
    Pointer,
    Outcome,
    Sample(i64),
    NameControl(i64),
    Control(i64),
}

impl LookupKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Join => "join",
            Self::FirstPost => "first_post",
            Self::Pointer => "pointer",
            Self::Outcome => "outcome",
            Self::Sample(_) => "sample",
            Self::NameControl(_) => "name_control",
            Self::Control(_) => "control",
        }
    }

    fn is_sample(self) -> bool {
        matches!(self, Self::Sample(_) | Self::NameControl(_) | Self::Control(_))
    }

    fn priority(self) -> u8 {
        match self {
            Self::Join => 0,
            Self::FirstPost | Self::Pointer | Self::Outcome => 1,
            Self::Sample(_) => 2,
            Self::NameControl(_) | Self::Control(_) => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Request {
    pub chat: i64,
    pub user: i64,
    pub episode: i64,
    pub kind: LookupKind,
}

pub(crate) fn enabled(settings: &Settings, chat: i64) -> bool {
    #[cfg(test)]
    if settings.test_disable_feature_capture {
        return false;
    }
    settings.chat_allowed(chat)
        && settings.moderation_mode_for(chat) != ModerationMode::Off
        && (settings.learner_credentials().is_some() || settings.join_rule_learning())
}

pub(crate) async fn capture(
    settings: &Settings,
    db: &Db,
    queue: Option<&ProfileQueue>,
    chat: i64,
    user: i64,
    at: i64,
    event: Event,
) {
    if at <= 0 || user <= 0 || !enabled(settings, chat) {
        return;
    }
    let result = if settings.learner_credentials().is_some() {
        db.feature_event(
            chat,
            user,
            at,
            event,
            settings.learner_profile_signals,
            settings.learner_new_account_id_cutoff,
        )
        .await
    } else {
        db.capture_join_rule_event(chat, user, at, event, settings.learner_new_account_id_cutoff)
            .await
    };
    match result {
        Ok(request) => {
            if let (Some(queue), Some(request)) = (queue, request) {
                queue.push(request);
            }
        }
        Err(_) => tracing::warn!(
            chat_id = chat,
            user_id = user,
            code = "db",
            "could not capture learner member feature"
        ),
    }
}

struct ProfileSource<'a> {
    db: &'a Db,
    chat: i64,
    user: i64,
    at: i64,
}

impl ProfileSource<'_> {
    async fn key(&self) -> Option<Vec<u8>> {
        let mut proposed = [0; 32];
        match getrandom::fill(&mut proposed) {
            Ok(()) => match self.db.feature_key(self.chat, self.at, proposed).await {
                Ok(key) => Some(key),
                Err(_) => {
                    self.warn("db");
                    None
                }
            },
            Err(_) => {
                self.warn("random");
                None
            }
        }
    }

    fn warn(&self, code: &'static str) {
        tracing::warn!(
            chat_id = self.chat,
            user_id = self.user,
            code,
            "could not derive learner profile feature"
        );
    }

    async fn confirmed(&self, prepared: &spam::Prepared, test_handle: Option<&str>) -> Option<bool> {
        if prepared.destinations.is_empty() {
            return Some(false);
        }
        match self
            .db
            .registry_snapshot(self.chat, prepared, HashSet::new(), self.at, None)
            .await
        {
            Ok(snapshot) => Some(prepared.destinations.iter().any(|d| {
                !snapshot.exempts(d)
                    && (test_handle.is_some_and(|handle| d.kind == spam::DestKind::Handle && d.value == handle)
                        || snapshot.confirmed_destinations.contains(&d.value)
                        || spam::url_host_key(d).is_some_and(|key| snapshot.confirmed_destinations.contains(&key)))
            })),
            Err(_) => {
                self.warn("registry");
                None
            }
        }
    }

    async fn apply_linked_channel(&self, profile: &mut Profile, linked: &LinkedChannel, test_handle: Option<&str>) {
        if self.confirmed(&linked.prepared, test_handle).await == Some(true) {
            profile.confirmed_signal = true;
            profile.channel_flags = Some(profile.channel_flags.unwrap_or(0) | HAS_CHANNEL | CHANNEL_DEST);
        }
    }

    async fn profile(
        &self,
        chat: Option<&Chat>,
        photos: Option<&UserProfilePhotos>,
        sweep_user: Option<&User>,
    ) -> Profile {
        let mut profile = Profile::default();
        let key = self.key().await;
        if let Some(chat) = chat {
            let mut own_handles = HashSet::new();
            own_handles.extend(chat.username.as_deref().map(handle));
            if let Some(user) = sweep_user {
                own_handles.extend(user.username.as_deref().map(handle));
                if let Some(active) = chat.raw["active_usernames"].as_array() {
                    own_handles.extend(active.iter().filter_map(|value| value.as_str()).map(handle));
                }
            }
            let channel = chat
                .personal_chat
                .as_deref()
                .filter(|channel| sweep_user.is_none() || (channel.kind == "channel" && channel.id < 0));
            let channel_username = channel.and_then(|c| c.username.as_deref());
            // Mask the channel's own handle when extracting advertised destinations from text.
            own_handles.extend(channel_username.map(handle));
            let mut destinations = BTreeSet::new();
            let bio = chat.bio.as_deref().unwrap_or_default();
            let mut prepared = prepare(bio);
            prepared.destinations.retain(|d| !own_handles.contains(&d.value));
            destinations.extend(prepared.destinations.iter().map(|d| d.value.clone()));
            profile.bio = Some(bio_features(bio, &prepared, key.as_deref()));
            profile.confirmed = self.confirmed(&prepared, None).await;
            profile.confirmed_signal = profile.confirmed == Some(true);
            profile.channel_flags = Some(0);
            if let Some(channel) = channel {
                let mut channel_dest = false;
                let ordinary_username = channel_username.filter(|_| sweep_user.is_none());
                for value in [channel.title.as_deref(), ordinary_username].into_iter().flatten() {
                    let mut prepared = prepare(value);
                    prepared.destinations.retain(|d| !own_handles.contains(&d.value));
                    profile.confirmed_signal |= self.confirmed(&prepared, None).await == Some(true);
                    for dest in prepared.destinations {
                        channel_dest = true;
                        destinations.insert(dest.value);
                    }
                }
                profile.channel_flags = Some(HAS_CHANNEL | if channel_dest { CHANNEL_DEST } else { 0 });
                if let Some(linked) = sweep_user.and_then(|user| linked_channel(chat, user)) {
                    self.apply_linked_channel(&mut profile, &linked, None).await;
                }
            }
            if let Some(key) = key.as_deref() {
                profile.destinations = Some(
                    destinations
                        .iter()
                        .take(16)
                        .map(|value| hashed(key, b"dest", value))
                        .collect::<Vec<_>>()
                        .join(","),
                );
            }
        }
        if let Some(photos) = photos
            && let Some(total) = photos.raw["total_count"].as_u64()
        {
            profile.photo_bucket = Some(match total {
                0 => "0",
                1 => "1",
                _ => "2+",
            });
            profile.avatar = crate::tg::media::avatar_identity(photos)
                .zip(key.as_deref())
                .map(|(id, key)| hashed(key, b"avatar", id));
        }
        profile
    }
}

fn handle(name: &str) -> String {
    name.trim_start_matches('@').to_ascii_lowercase()
}

pub(crate) struct LinkedChannel {
    pub id: i64,
    pub handle: String,
    prepared: spam::Prepared,
}

pub(crate) fn linked_channel(profile: &Chat, user: &User) -> Option<LinkedChannel> {
    if profile.id != user.id || user.id <= 0 || profile.kind != "private" {
        return None;
    }
    let channel = profile
        .personal_chat
        .as_deref()
        .filter(|channel| channel.kind == "channel" && channel.id < 0)?;
    let username = channel
        .username
        .as_deref()
        .filter(|name| (4..=32).contains(&name.len()))?;
    let exact = username.to_ascii_lowercase();
    let active = profile.raw["active_usernames"].as_array().into_iter().flatten();
    if [profile.username.as_deref(), user.username.as_deref()]
        .into_iter()
        .flatten()
        .chain(active.filter_map(|value| value.as_str()))
        .any(|name| handle(name) == exact)
    {
        return None;
    }
    let mut prepared = prepare(&format!("@{username}"));
    prepared
        .destinations
        .retain(|d| d.kind == spam::DestKind::Handle && d.value == exact);
    (!prepared.destinations.is_empty()).then_some(LinkedChannel {
        id: channel.id,
        handle: exact,
        prepared,
    })
}

pub(crate) async fn test_sweep_profile(
    db: &Db,
    chat: i64,
    user: &User,
    at: i64,
    profile: &Chat,
    attribution: (i64, &str),
) -> Option<Profile> {
    let linked = linked_channel(profile, user)?;
    if (linked.id, linked.handle.as_str()) != attribution {
        return None;
    }
    let source = ProfileSource {
        db,
        chat,
        user: user.id,
        at,
    };
    let mut features = Profile::default();
    source
        .apply_linked_channel(&mut features, &linked, Some(attribution.1))
        .await;
    features.confirmed_signal.then_some(features)
}

fn prepare(text: &str) -> spam::Prepared {
    spam::prepare(&Authored {
        text: text.to_owned(),
        ..Default::default()
    })
}

fn bio_features(text: &str, prepared: &spam::Prepared, key: Option<&[u8]>) -> Bio {
    let text = text.trim();
    Bio {
        flags: (if text.is_empty() { 0 } else { HAS_BIO })
            | (if prepared.destinations.is_empty() { 0 } else { BIO_DEST })
            | (if spam::profile_ad_lexicon(&prepared.norm) {
                BIO_AD
            } else {
                0
            }),
        hmac: key.filter(|_| !text.is_empty()).map(|key| hashed(key, b"bio", text)),
    }
}

pub(crate) fn hashed(key: &[u8], domain: &[u8], value: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(domain);
    mac.update(b"\0");
    mac.update(value.as_bytes());
    hex::encode(&mac.finalize().into_bytes()[..16])
}

pub(crate) async fn name_emoji_digest(db: &Db, chat: i64, user: &User, at: i64) -> Option<[u8; 16]> {
    let sequence = emoji::observed_name(user)?;
    if sequence.is_empty() {
        return Some([0; 16]);
    }
    let key = ProfileSource {
        db,
        chat,
        user: user.id,
        at,
    }
    .key()
    .await?;
    let mut digest = [0; 16];
    hex::decode_to_slice(emoji::name_digest(&key, &sequence), &mut digest).ok()?;
    Some(digest)
}

pub(crate) async fn request_bio(db: &Db, chat: i64, user: &User, at: i64, text: &str) -> Option<Bio> {
    let key = ProfileSource {
        db,
        chat,
        user: user.id,
        at,
    }
    .key()
    .await?;
    let mut prepared = prepare(text);
    if let Some(username) = &user.username {
        prepared.destinations.retain(|d| d.value != handle(username));
    }
    Some(bio_features(text, &prepared, Some(&key)))
}

pub(crate) async fn existing_profile(db: &Db, chat: i64, user: i64, at: i64, profile: &Chat) -> Profile {
    ProfileSource { db, chat, user, at }
        .profile(Some(profile), None, None)
        .await
}

pub(crate) async fn sweep_profile(
    db: &Db,
    chat: i64,
    user: &User,
    at: i64,
    profile: Option<&Chat>,
    photos: Option<&UserProfilePhotos>,
) -> Profile {
    let profile = profile.filter(|profile| user.id > 0 && profile.id == user.id && profile.kind == "private");
    ProfileSource {
        db,
        chat,
        user: user.id,
        at,
    }
    .profile(profile, photos, Some(user))
    .await
}

#[derive(Default)]
struct Pending {
    requests: VecDeque<Request>,
    join_waiters: HashMap<Request, oneshot::Sender<JoinSnapshot>>,
    last_control_hour: Option<i64>,
    dropped: u64,
    join_dropped: u64,
}

impl Pending {
    fn drop_front_join(&mut self) -> bool {
        if self
            .requests
            .front()
            .is_some_and(|request| request.kind == LookupKind::Join)
        {
            let request = self.requests.pop_front().expect("front is a join");
            self.join_waiters.remove(&request);
            self.join_dropped = self.join_dropped.saturating_add(1);
            true
        } else {
            false
        }
    }

    fn expire_samples(&mut self, day: i64) {
        self.requests
            .retain(|request| !matches!(request.kind, LookupKind::Sample(queued) | LookupKind::NameControl(queued) | LookupKind::Control(queued) if queued != day));
    }
}

#[derive(Default)]
pub(crate) struct ProfileQueue {
    pending: Mutex<Pending>,
    ready: Notify,
    pub(crate) avatar: std::sync::OnceLock<crate::avatar::Queue>,
}

impl ProfileQueue {
    pub(crate) fn push(&self, request: Request) {
        self.enqueue(request, None);
    }

    pub(crate) async fn wait_for_join(&self, request: Request) -> Option<(JoinSnapshot, bool)> {
        let deadline = Instant::now() + Duration::from_millis(1500);
        let (reply, result) = oneshot::channel();
        self.enqueue(request, Some(reply));
        let snapshot = timeout_at(deadline, result).await.ok()?.ok()?;
        // Tokio may return a ready response on the same poll that observes the deadline.
        Some((snapshot, Instant::now() < deadline))
    }

    fn enqueue(&self, request: Request, reply: Option<oneshot::Sender<JoinSnapshot>>) {
        let mut pending = self.pending.lock().expect("profile queue poisoned");
        if !pending.requests.contains(&request) {
            let priority = request.kind.priority();
            if pending.requests.len() == QUEUE_CAPACITY {
                pending.dropped = pending.dropped.saturating_add(1);
                if matches!(request.kind, LookupKind::NameControl(_) | LookupKind::Control(_)) {
                    return;
                }
                // Join priority applies to service order. A full queue must still admit
                // learning work and samples, and a new join must not displace them.
                if !pending.drop_front_join() {
                    if request.kind == LookupKind::Join {
                        pending.join_dropped = pending.join_dropped.saturating_add(1);
                        return;
                    }
                    if request.kind.is_sample() {
                        return;
                    }
                    if pending.requests.back().is_some_and(|r| r.kind.is_sample()) {
                        pending.requests.pop_back();
                    } else {
                        pending.requests.pop_front();
                    }
                }
            }
            let index = pending
                .requests
                .iter()
                .position(|r| r.kind.priority() > priority)
                .unwrap_or(pending.requests.len());
            pending.requests.insert(index, request);
            self.ready.notify_one();
        }
        if let Some(reply) = reply {
            pending.join_waiters.insert(request, reply);
        }
    }

    #[cfg(test)]
    fn pop(&self) -> Option<Request> {
        self.pending
            .lock()
            .expect("profile queue poisoned")
            .requests
            .pop_front()
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.pending.lock().expect("profile queue poisoned").dropped
    }

    pub(crate) fn join_dropped(&self) -> u64 {
        self.pending.lock().expect("profile queue poisoned").join_dropped
    }

    pub(crate) async fn sample(&self, db: &Db, settings: Arc<Settings>, now: i64) -> Result<(), crate::db::DbError> {
        let limit = settings.learner_trusted_sample_per_day.min(QUEUE_CAPACITY);
        if trusted_reserve(settings.learner_profile_lookups_per_hour, limit) == 0 {
            return Ok(());
        }
        let hour = now.div_euclid(3600);
        let mut queued = {
            let mut pending = self.pending.lock().expect("profile queue poisoned");
            pending.expire_samples(now.div_euclid(DAY));
            if pending.last_control_hour == Some(hour) {
                return Ok(());
            }
            pending
                .requests
                .iter()
                .filter(|r| r.kind.is_sample())
                .map(|r| (r.chat, r.user))
                .collect::<HashSet<_>>()
        };
        // A process restart must not replenish the shared daily allowance.
        let used = db.profile_lookup_counts(now).await?.1 as usize;
        let remaining = settings
            .learner_trusted_sample_per_day
            .saturating_sub(used + queued.len())
            .min(limit);
        if remaining == 0 {
            self.pending.lock().expect("profile queue poisoned").last_control_hour = Some(hour);
            return Ok(());
        }
        let mut followups = Vec::new();
        if settings.join_rule_learning() {
            // A complete control can also fill the older name review card.
            // A photo failure must not discard an otherwise valid status.
            followups = db
                .control_candidates(settings.clone(), now, remaining, self.avatar.get().is_some())
                .await?;
            followups.extend(db.name_control_candidates(settings.clone(), now, remaining).await?);
        }
        let ordinary = db.trusted_profile_sample(settings, now, remaining).await?;
        let mut followups = followups.into_iter();
        let mut selected = Vec::with_capacity(remaining);
        // Only an allocated slot can exclude a member from the other stream.
        // With a full overlap each stream still gets its share, with no double queries.
        for r in followups.by_ref() {
            if queued.insert((r.chat, r.user)) {
                selected.push(r);
                if selected.len() >= remaining.div_ceil(2) {
                    break;
                }
            }
        }
        for r in ordinary.into_iter().chain(followups) {
            if selected.len() == remaining {
                break;
            }
            if queued.insert((r.chat, r.user)) {
                selected.push(r);
            }
        }
        for request in selected {
            self.push(request);
        }
        self.pending.lock().expect("profile queue poisoned").last_control_hour = Some(hour);
        Ok(())
    }
}

fn trusted_reserve(rate: u64, daily_sample: usize) -> u64 {
    if rate < 2 || daily_sample == 0 {
        return 0;
    }
    (rate / 6).max(1).min(u64::try_from(daily_sample).unwrap_or(u64::MAX))
}

struct Limit {
    rate: u64,
    reserve: u64,
    join_capacity: u64,
    tokens: f64,
    last: Instant,
    pause: Instant,
    ordinary: VecDeque<Instant>,
    joins: VecDeque<Instant>,
    trusted: VecDeque<Instant>,
}

impl Limit {
    fn new(per_hour: u64, daily_sample: usize) -> Self {
        let now = Instant::now();
        let reserve = trusted_reserve(per_hour, daily_sample);
        let learning_floor = if per_hour >= 3 { (per_hour / 6).max(1) } else { 0 };
        Self {
            rate: per_hour,
            reserve,
            join_capacity: per_hour - reserve - learning_floor,
            tokens: 1.0,
            last: now,
            pause: now,
            ordinary: VecDeque::new(),
            joins: VecDeque::new(),
            trusted: VecDeque::new(),
        }
    }

    fn capacity_at(&mut self, now: Instant, kind: LookupKind) -> Option<Instant> {
        if kind.is_sample() {
            return Self::next_slot(now, &mut self.trusted, self.reserve);
        }
        let ordinary = Self::next_slot(now, &mut self.ordinary, self.rate - self.reserve)?;
        if kind == LookupKind::Join {
            let join = Self::next_slot(now, &mut self.joins, self.join_capacity)?;
            return Some(ordinary.max(join));
        }
        Some(ordinary)
    }

    fn next_slot(now: Instant, used: &mut VecDeque<Instant>, capacity: u64) -> Option<Instant> {
        const HOUR: Duration = Duration::from_secs(3600);
        if capacity == 0 {
            return None;
        }
        while used.front().is_some_and(|&at| now.duration_since(at) >= HOUR) {
            used.pop_front();
        }
        if used.len() as u64 >= capacity {
            return used.front().map(|&at| at + HOUR);
        }
        Some(now)
    }

    fn ready(&mut self, now: Instant, kind: LookupKind) -> Option<Instant> {
        let capacity = self.capacity_at(now, kind)?;
        let rate = self.rate as f64;
        self.tokens = (self.tokens + (now - self.last).as_secs_f64() * rate / 3600.0).min(1.0);
        self.last = now;
        Some(
            capacity
                .max(self.pause)
                .max(now + Duration::from_secs_f64((1.0 - self.tokens) * 3600.0 / rate)),
        )
    }

    fn consume(&mut self, now: Instant, kind: LookupKind) {
        self.tokens = 0.0;
        self.last = now;
        if kind.is_sample() {
            self.trusted.push_back(now);
        } else {
            self.ordinary.push_back(now);
            if kind == LookupKind::Join {
                self.joins.push_back(now);
            }
        }
    }

    fn pause(&mut self, secs: u64) {
        self.pause = self
            .pause
            .max(Instant::now() + Duration::from_secs(secs.clamp(60, u64::from(u32::MAX))));
    }
}

pub(crate) fn launch(
    settings: Arc<Settings>,
    db: Db,
    bot: Bot,
    verifier: Arc<Verifier>,
    clock: Arc<dyn Clock>,
) -> Option<(Arc<ProfileQueue>, tokio::task::JoinHandle<()>)> {
    if settings.learner_credentials().is_none() && !settings.join_rule_learning() {
        return None;
    }
    if settings.learner_profile_lookups_per_hour == 0 {
        return None;
    }
    let queue = verifier.profile_lookup_queue();
    let worker = Worker {
        queue: queue.clone(),
        db,
        bot,
        verifier,
        clock,
        limit: Limit::new(
            settings.learner_profile_lookups_per_hour,
            settings.learner_trusted_sample_per_day,
        ),
        settings,
    };
    Some((queue, tokio::spawn(worker.run())))
}

struct Worker {
    queue: Arc<ProfileQueue>,
    db: Db,
    bot: Bot,
    verifier: Arc<Verifier>,
    clock: Arc<dyn Clock>,
    limit: Limit,
    settings: Arc<Settings>,
}

enum QueueStep {
    Fetch(Request),
    WaitUntil(Instant),
    WaitForRequest,
}

impl Worker {
    async fn run(mut self) {
        loop {
            match self.next_request() {
                QueueStep::Fetch(request) => {
                    if enabled(&self.settings, request.chat) {
                        self.fetch(request).await;
                    }
                }
                QueueStep::WaitUntil(wake) => tokio::select! {
                    _ = sleep_until(wake) => {},
                    _ = self.queue.ready.notified() => {},
                },
                QueueStep::WaitForRequest => self.queue.ready.notified().await,
            }
        }
    }

    fn next_request(&mut self) -> QueueStep {
        let wall = self.clock.unix_seconds();
        let now = Instant::now();
        let mut pending = self.queue.pending.lock().expect("profile queue poisoned");
        pending.expire_samples(wall.div_euclid(DAY));
        if self.limit.capacity_at(now, LookupKind::Join) != Some(now) {
            while pending.drop_front_join() {}
        }
        let Some(first) = pending.requests.front() else {
            return QueueStep::WaitForRequest;
        };
        let ordinary = if first.kind.is_sample() {
            None
        } else {
            self.limit.ready(now, first.kind)
        };
        if ordinary == Some(now) {
            return QueueStep::Fetch(pending.requests.pop_front().expect("ordinary request"));
        }
        if let Some(sample_index) = pending.requests.iter().position(|request| request.kind.is_sample()) {
            let sample = self.limit.ready(now, pending.requests[sample_index].kind);
            if sample == Some(now) {
                return QueueStep::Fetch(pending.requests.remove(sample_index).expect("sample request"));
            }
            let midnight = now + Duration::from_secs((DAY - wall.rem_euclid(DAY)) as u64);
            return QueueStep::WaitUntil(ordinary.into_iter().chain(sample).fold(midnight, Instant::min));
        }
        QueueStep::WaitUntil(ordinary.expect("ordinary requests use the hourly bucket"))
    }

    async fn claim(&self, request: Request, at: i64, record: bool) -> Option<ProfileClaim> {
        match self.db.claim_profile(request, at, record).await {
            Ok(eligible) => eligible,
            Err(_) => {
                tracing::warn!(
                    chat_id = request.chat,
                    user_id = request.user,
                    code = "claim",
                    "could not claim learner profile lookup"
                );
                None
            }
        }
    }

    async fn fetch(&mut self, request: Request) {
        let Request { chat, user, .. } = request;
        let join_waiter = self
            .queue
            .pending
            .lock()
            .expect("profile queue poisoned")
            .join_waiters
            .remove(&request)
            .filter(|reply| !reply.is_closed());
        let join_waiting = join_waiter.is_some();
        // A join waiting for its result already holds the member lock. Other requests
        // cross the handler's lock as a barrier without holding it across Telegram calls.
        if !join_waiting {
            let Some(guard) = self.verifier.try_user_lock(chat, user) else {
                self.queue.push(request);
                sleep(Duration::from_millis(25)).await;
                return;
            };
            drop(guard);
        }
        if matches!(request.kind, LookupKind::Control(_)) {
            if self.fetch_control(request).await.is_err() {
                tracing::warn!("could not refresh a member control profile");
            }
            return;
        }
        if matches!(request.kind, LookupKind::NameControl(_)) {
            if let Err(error) = self.fetch_name_control(request).await {
                tracing::warn!(%error, "could not sample a name review control");
            }
            return;
        }
        let bot = self.bot.clone();
        let sample = request.kind.is_sample();
        let check_role = request.kind == LookupKind::FirstPost || sample;
        let mut identity = None;
        if check_role {
            if self.claim(request, self.clock.unix_seconds(), false).await.is_none() {
                return;
            }
            self.limit.consume(Instant::now(), request.kind);
            let member = self.call(request, false, bot.get_chat_member(chat, user)).await;
            let Some(member) = member.filter(|member| {
                member.user.id == user
                    && !member.user.is_bot
                    && match member.status.as_str() {
                        "member" => true,
                        "restricted" => member.is_member || !sample,
                        "left" | "kicked" => !sample,
                        _ => false,
                    }
            }) else {
                return;
            };
            if self.limit.pause > Instant::now() {
                return;
            }
            if member.status == "member" || (member.status == "restricted" && member.is_member) {
                identity = Some(Identity::from(&member.user));
            }
        }
        let claimed_at = self.clock.unix_seconds();
        let Some(claim) = self.claim(request, claimed_at, true).await else {
            return;
        };
        if !check_role {
            self.limit.consume(Instant::now(), request.kind);
        }
        let pause_before_reads = self.limit.pause;
        let profile = if self.limit.pause > Instant::now() {
            None
        } else {
            self.call(request, join_waiting, bot.profile_chat(user))
                .await
                .filter(|profile| profile.id == user)
        };
        let photos = if self.limit.pause > Instant::now() {
            None
        } else {
            self.call(request, join_waiting, bot.profile_photos(user)).await
        };
        if sample && self.limit.pause > pause_before_reads {
            if self.db.rollback_sample_claim(request, claimed_at, claim).await.is_err() {
                tracing::warn!(
                    chat_id = chat,
                    user_id = user,
                    code = "rollback",
                    "could not release paused learner profile sample"
                );
            }
            return;
        }
        if profile.is_none() && photos.is_none() && !sample {
            return;
        }
        let at = self.clock.unix_seconds();
        let mut values = ProfileSource {
            db: &self.db,
            chat,
            user,
            at,
        }
        .profile(profile.as_ref(), photos.as_ref(), None)
        .await;
        values.identity = identity;
        if (request.kind == LookupKind::Join || values.identity.is_some())
            && let Some(profile) = &profile
        {
            values.status_rule = emoji::status_rule(&self.db, &self.settings, chat, user, profile, at).await;
        }
        values.complete = profile.is_some() && photos.is_some();
        // An exact status plus identity is observable without a photograph.
        // Other profile traits remain unknown until the whole lookup succeeds.
        let evaluate_join = (values.complete || values.status_rule.is_some_and(|rule| rule > 0))
            && request.kind == LookupKind::Join
            && self.settings.join_rules != crate::config::JoinRulesMode::Off;
        let result = if self.settings.learner_credentials().is_some() {
            self.db
                .store_profile(
                    request,
                    claimed_at,
                    at,
                    values,
                    self.settings.learner_profile_signals,
                    self.settings.learner_new_account_id_cutoff,
                )
                .await
        } else {
            self.db
                .store_join_rule_evidence_profile(
                    request,
                    claimed_at,
                    at,
                    values,
                    self.settings.learner_new_account_id_cutoff,
                )
                .await
        };
        if result.is_ok()
            && let (Some(queue), Some(photos)) = (self.queue.avatar.get(), &photos)
        {
            queue.observe(request, photos);
        }
        if result.is_err() {
            tracing::warn!(
                chat_id = chat,
                user_id = user,
                code = "store",
                "could not store learner profile features"
            );
        } else if evaluate_join {
            if let Some(reply) = join_waiter
                && !reply.is_closed()
                && let Ok(Some((snapshot, _))) = self.db.join_rule_profile(chat, user, request.episode, at).await
                && reply.send(snapshot).is_ok()
            {
                return;
            }
            let _guard = self.verifier.user_lock(chat, user).await;
            if let Err(error) = self.record_join_profile_hits(request, at).await {
                tracing::warn!(%error, "could not record join profile shadow hits");
            }
        }
    }

    // Only used when the independent control sampler did not select this account.
    async fn fetch_name_control(&mut self, request: Request) -> Result<(), crate::db::DbError> {
        let claimed = self.clock.unix_seconds();
        if !self
            .db
            .claim_name_control(request, claimed, self.settings.learner_trusted_sample_per_day)
            .await?
        {
            return Ok(());
        }
        self.limit.consume(Instant::now(), request.kind);
        let pause = self.limit.pause;
        let observation = self.read_control_profile(request).await;
        if self.limit.pause > pause {
            self.db.release_name_control(request, claimed).await?;
        } else if let Some((profile, _)) = observation
            && let (Some(identity), Some(photo), Some(bio)) = (profile.identity, profile.photo_bucket, profile.bio)
        {
            let _guard = self.verifier.user_lock(request.chat, request.user).await;
            let now = self.clock.unix_seconds();
            self.db
                .save_name_control(request, claimed, now, identity, photo, bio.flags)
                .await?;
        }
        Ok(())
    }

    async fn record_join_profile_hits(&self, request: Request, at: i64) -> Result<(), crate::db::DbError> {
        let rules = self.db.live_join_rules().await?;
        if rules.iter().any(|rule| rule.rule.needs_profile())
            && let Some((snapshot, gate_at)) = self
                .db
                .join_rule_profile(request.chat, request.user, request.episode, at)
                .await?
        {
            let hits = rules
                .iter()
                .filter(|rule| {
                    rule.rule.needs_profile()
                        && rule.rule.matches(&snapshot.traits(request.user, rule.rule.cutoff)) == Some(true)
                })
                .map(|rule| rule.id)
                .collect();
            self.db
                .record_join_rule_hits(hits, request.chat, request.user, gate_at)
                .await?;
        }
        Ok(())
    }

    async fn call<T>(
        &mut self,
        request: Request,
        join_waiting: bool,
        future: impl Future<Output = Result<T, TgError>>,
    ) -> Option<T> {
        if matches!(request.kind, LookupKind::NameControl(_) | LookupKind::Control(_)) {
            // Follow-ups share a worker with joins that can be waiting for
            // a profile under this same member lock.
            drop(self.verifier.try_user_lock(request.chat, request.user)?);
        } else if !join_waiting {
            drop(self.verifier.user_lock(request.chat, request.user).await);
        }
        let start = Instant::now();
        let result = timeout(Duration::from_secs(10), future).await;
        if start.elapsed() >= Duration::from_secs(5) {
            self.limit.pause(60);
        }
        let code = match result {
            Ok(Ok(value)) => return Some(value),
            Ok(Err(error)) => {
                if error.code == 429 {
                    self.limit.pause(error.retry_after.unwrap_or(60));
                }
                error.code
            }
            Err(_) => 0,
        };
        tracing::warn!(
            chat_id = request.chat,
            user_id = request.user,
            code,
            "learner profile lookup failed"
        );
        None
    }
}

#[derive(Default)]
pub(crate) struct Stats {
    pub positive: [(i64, i64); 11],
    pub baseline: [(i64, i64); 11],
    pub trusted: i64,
}

pub(crate) struct Window {
    pub since: i64,
    pub now: i64,
}

pub(crate) async fn append_lookup_counts(db: &Db, now: i64, text: &mut String) {
    match db.profile_lookup_counts(now).await {
        Ok(([first_post, pointer, outcome, sample], today)) => {
            let _ = write!(
                text,
                "\n個人檔案查詢（近 24 小時）：首次發文 {first_post}、近期入群 {pointer}、處置結果 {outcome}、對照抽樣 {sample}\n今日對照抽樣（UTC，含姓名審核補抽）：{today}"
            );
        }
        Err(_) => text.push_str("\n個人檔案查詢統計暫時無法取得"),
    }
}

pub(crate) async fn append_stats(db: &Db, settings: &Settings, now: i64, text: &mut String, limit: usize) {
    let window = Window {
        since: crate::learner::since(settings, now),
        now,
    };
    match db.feature_stats(window).await {
        Ok(stats) => stats.append(text, settings.learner_lookback_days, limit),
        Err(_) => tracing::warn!(code = "db", "could not aggregate learner member features"),
    }
}

impl Stats {
    fn append(&self, text: &mut String, days: i64, limit: usize) {
        let mut remaining = limit.saturating_sub(text.encode_utf16().count());
        let header = format!("\n\n被踢帳號特徵（近 {days} 天）\n可信任成員 {} 位", self.trusted);
        if header.encode_utf16().count() > remaining {
            return;
        }
        remaining -= header.encode_utf16().count();
        text.push_str(&header);
        const ROWS: [&str; 11] = [
            "Premium",
            "純拉丁字母姓名",
            "特殊字體姓名",
            "沒有大頭貼",
            "簡介含宣傳連結或帳號",
            "簡介曾變更",
            "發文後 60 秒內離群",
            "發文後 60 秒內編輯",
            "入群後 10 分鐘內首次發文",
            "引導查看個人檔案",
            "短訊息以連續表情符號結尾",
        ];
        for (index, row) in ROWS.iter().enumerate() {
            let line = format!(
                "\n{row}　被踢 {}｜一般 {}",
                cell(self.positive[index]),
                cell(self.baseline[index])
            );
            let len = line.encode_utf16().count();
            if len > remaining {
                break;
            }
            remaining -= len;
            text.push_str(&line);
        }
    }
}

fn cell((count, total): (i64, i64)) -> String {
    if total < 5 {
        return "樣本不足".into();
    }
    let percent = (i128::from(count) * 100 + i128::from(total) / 2) / i128::from(total);
    format!("{count}/{total}（{percent}%）")
}

#[cfg(test)]
mod tests;
