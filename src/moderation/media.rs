use std::time::Duration;

use serde::Deserialize;
use tokio::time::timeout;

use super::{Action, Analysis, JudgeInput, JudgeOutcome, LlmMode, Moderation, Reason, digest, strong_decision};
use crate::judge::{Supplement, call_timeout, gemini};
use crate::tg::{
    media::{DownloadError, MediaRef},
    types::Message,
};

pub(super) struct Attachment {
    file: MediaRef,
    pub(super) tag: String,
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
    pub(super) async fn attachment(&self, message: &Message, now: i64) -> Option<Attachment> {
        if !self.settings.llm_media_enabled_for(message.chat.id)
            || self.judge.is_none()
            || self.profile_lookup.is_none()
            || message.sender_chat.is_some()
            || message.from.as_ref().is_none_or(|user| user.is_bot)
        {
            return None;
        }
        let file = MediaRef::from_message(&message.raw)?;
        let tag = self.db.media_hmac(message.chat.id, now, file.identity()).await.ok()?;
        Some(Attachment { file, tag })
    }

    pub(super) async fn judge_media(
        &self,
        attachment: &Attachment,
        input: &JudgeInput,
        message: &Message,
        now: i64,
        analysis: &mut Analysis,
        can_ban: bool,
    ) -> Option<Action> {
        let (bot, _) = self.profile_lookup.as_ref()?;
        let judge = self.judge.as_ref()?;
        let permit = self.media_slots.try_acquire().ok();
        let bytes = if permit.is_some() {
            match timeout(Duration::from_secs(4), attachment.file.download(bot)).await {
                Ok(Ok(bytes)) => Some(bytes),
                Ok(Err(DownloadError::Invalid)) => return None,
                Ok(Err(DownloadError::Unavailable)) | Err(_) => None,
            }
        } else {
            None
        };
        let chat = message.chat.id;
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
