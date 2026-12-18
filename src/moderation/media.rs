use std::time::Duration;

use serde::Deserialize;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::timeout;

use super::{Action, Analysis, JudgeInput, JudgeOutcome, LlmMode, Moderation, Reason, digest, strong_decision};
use crate::judge::{Supplement, call_timeout, gemini};
use crate::model::Authored;
use crate::teaching::{Hit, Matcher, Quality};
use crate::tg::{
    media::{DownloadError, MediaRef},
    types::Message,
};

pub(super) struct Attachment {
    file: MediaRef,
    pub(super) tag: String,
    // Local matching and the optional judge share one bounded download, including failures.
    download: Option<Result<Vec<u8>, DownloadError>>,
    permit: Option<OwnedSemaphorePermit>,
}

#[derive(Deserialize)]
struct MediaTag {
    media_hmac: Option<String>,
}

/// Changing an attachment creates a revision without making a reused caption earn clean credit again.
pub(super) fn same_attachment(snapshot: &str, tag: Option<&str>) -> bool {
    serde_json::from_str::<MediaTag>(snapshot).is_ok_and(|old| old.media_hmac.as_deref() == tag)
}

impl Moderation {
    pub(super) async fn attachment(&self, message: &Message, now: i64, matching: bool) -> Option<Attachment> {
        let judge = self.settings.llm_media_enabled_for(message.chat.id)
            && self.judge.is_some()
            && self.profile_lookup.is_some();
        if !matching && !judge || message.sender_chat.is_some() || message.from.as_ref().is_none_or(|user| user.is_bot)
        {
            return None;
        }
        let file = MediaRef::from_message(&message.raw)?;
        let tag = self.db.media_hmac(message.chat.id, now, file.identity()).await.ok()?;
        Some(Attachment {
            file,
            tag,
            download: None,
            permit: None,
        })
    }

    async fn fetch(&self, attachment: &mut Attachment) {
        if attachment.download.is_some() {
            return;
        }
        attachment.permit = self.media_slots.clone().try_acquire_owned().ok();
        attachment.download = Some(match (&self.profile_lookup, &attachment.permit) {
            (Some((bot, _)), Some(_)) => timeout(Duration::from_secs(4), attachment.file.download(bot))
                .await
                .unwrap_or(Err(DownloadError::Unavailable)),
            _ => Err(DownloadError::Unavailable),
        });
    }

    pub(super) async fn inspect_sample(
        &self,
        matcher: &Matcher,
        authored: &Authored,
        attachment: Option<&mut Attachment>,
    ) -> Option<Hit> {
        let Some(attachment) = attachment else {
            return matcher.inspect(authored, None);
        };
        let hit = matcher.inspect(authored, Some(&attachment.file));
        if hit.is_some_and(|h| h.quality == Quality::Exact) || !matcher.has_media(&attachment.file) {
            return hit;
        }
        self.fetch(attachment).await;
        let Some(Ok(bytes)) = &mut attachment.download else {
            return hit;
        };
        let (matched, original) = matcher
            .inspect_bytes(authored, &attachment.file, std::mem::take(bytes))
            .await;
        *bytes = original;
        matched.or(hit)
    }

    pub(super) async fn judge_media(
        &self,
        mut attachment: Attachment,
        input: &JudgeInput,
        message: &Message,
        now: i64,
        analysis: &mut Analysis,
        can_ban: bool,
    ) -> Option<Action> {
        let chat = message.chat.id;
        if !self.settings.llm_media_enabled_for(chat) {
            return None;
        }
        let (bot, _) = self.profile_lookup.as_ref()?;
        let judge = self.judge.as_ref()?;
        self.fetch(&mut attachment).await;
        let bytes = match attachment.download? {
            Ok(bytes) if !bytes.is_empty() => Some(bytes),
            Ok(_) | Err(DownloadError::Invalid) => return None,
            Err(DownloadError::Unavailable) => None,
        };
        let sender = message.from.as_ref()?.id;
        let member = timeout(Duration::from_secs(2), bot.get_chat_member(chat, sender))
            .await
            .ok()?
            .ok()?;
        if member.user.id != sender
            || member.user.raw["is_bot"] != false
            || !(member.status == "member" || member.status == "restricted" && member.is_member)
        {
            return None;
        }
        let mime = attachment.file.mime_type();
        let Some(bytes) = bytes else {
            if !self.settings.llm_ban_enabled_for(chat) {
                return None;
            }
            analysis.reasons.push(Reason {
                code: "media_unavailable".into(),
                points: 0.0,
                evidence: mime.into(),
            });
            return Some(Action::Review);
        };
        let scope = digest(&format!("media:{chat}"));
        let extra = Supplement::Media {
            scope: &scope,
            mime_type: mime,
            bytes: &bytes,
        };
        let verdict = timeout(
            call_timeout(&self.settings) + Duration::from_millis(250),
            judge.assess_supplement(input, extra),
        )
        .await;
        let (verdict, p_spam) = match verdict {
            Ok(ref verdict @ JudgeOutcome::Verdict { ref provider, p_spam })
                if provider == gemini::NAME && (0.0..=1.0).contains(&p_spam) =>
            {
                (verdict, p_spam)
            }
            _ if self.settings.llm_ban_enabled_for(chat) => {
                analysis.reasons.push(Reason {
                    code: "judge_refused".into(),
                    points: 0.0,
                    evidence: format!("Gemini {mime}"),
                });
                return Some(Action::Review);
            }
            _ => return None,
        };
        analysis.reasons.push(Reason {
            code: "media_judge".into(),
            points: 0.0,
            evidence: format!("Gemini {mime} {p_spam:.3}"),
        });
        if self.settings.llm_mode != LlmMode::Assist || p_spam < self.settings.llm_review_threshold {
            return None;
        }
        if can_ban
            && input.text.is_empty()
            && strong_decision(&self.settings, verdict)
            && self
                .db
                .confirmed_media(
                    chat,
                    sender,
                    now,
                    attachment.file.identity(),
                    &self.settings.shared_confirmation_peers(chat),
                )
                .await
                .unwrap_or(false)
        {
            analysis.reasons.push(Reason {
                code: "confirmed_media".into(),
                points: 0.0,
                evidence: mime.into(),
            });
            return Some(Action::Ban);
        }
        Some(Action::Review)
    }
}
