//! Local-only style observations. Queue Telegram metadata, never image buffers.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};

use crate::avatar_model::{Classifier, Style};
use crate::avatar_weights::{hint, weight};
use crate::clock::Clock;
use crate::config::Settings;
use crate::db::Db;
use crate::db::avatar_styles::Subject;
use crate::error::Error;
use crate::gate::verifier::Verifier;
use crate::learner_features::{self, ProfileQueue, Request};
use crate::tg::media::AvatarRef;
use crate::tg::types::UserProfilePhotos;
use crate::tg::{Bot, TgError};

#[cfg(test)]
mod tests;

pub(crate) fn enabled(settings: &Settings, chat: i64) -> bool {
    chat < 0
        && settings.learner_on
        && settings.learner_profile_signals
        && settings.admin_chat_id != Some(chat)
        && !settings.is_profile_attribution_test_chat(chat)
        && learner_features::enabled(settings, chat)
}

// Only a verified operator-installed model enables downloading thumbnails.
async fn load(settings: &Settings) -> std::io::Result<Option<Arc<Classifier>>> {
    let path = Path::new(&settings.db_path).with_file_name("avatar-style.onnx");
    if !settings.learner_on || !settings.learner_profile_signals || !path.try_exists()? {
        return Ok(None);
    }
    if !path.symlink_metadata()?.is_file() {
        return Err(std::io::Error::other("invalid model path"));
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: the Linux PR_SET_DUMPABLE operation takes a scalar flag and no pointers.
        let rc = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong, 0, 0, 0) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let model = tokio::task::spawn_blocking(move || Classifier::load(&path)).await??;
    Ok(Some(Arc::new(model)))
}

struct Job {
    chat: i64,
    user: i64,
    episode: Option<i64>,
    photo: AvatarRef,
    reply: Option<oneshot::Sender<Option<Style>>>,
}

pub(crate) struct Queue {
    settings: Arc<Settings>,
    sender: mpsc::Sender<Job>,
}

impl Queue {
    pub(crate) fn observe(&self, request: Request, photos: &UserProfilePhotos) {
        if enabled(&self.settings, request.chat)
            && let Some(photo) = AvatarRef::from_photos(photos)
        {
            let _ = self.sender.try_send(Job {
                chat: request.chat,
                user: request.user,
                episode: Some(request.episode),
                photo,
                reply: None,
            });
        }
    }
}

async fn infer(bot: &Bot, model: &Arc<Classifier>, photo: &AvatarRef) -> Result<Option<Style>, TgError> {
    let bytes = photo.download(bot).await?;
    let model = model.clone();
    // The fixed, size-bounded model runs serially, outside Tokio's event loop.
    Ok(tokio::task::spawn_blocking(move || model.classify(&bytes))
        .await
        .ok()
        .flatten())
}

pub(crate) async fn launch(
    profiles: Option<&ProfileQueue>,
    settings: Arc<Settings>,
    db: Db,
    bot: Bot,
    clock: Arc<dyn Clock>,
    verifier: std::sync::Weak<Verifier>,
) -> Option<tokio::task::JoinHandle<()>> {
    let profiles = profiles?;
    let model = match load(&settings).await {
        Ok(model) => model?,
        Err(_) => {
            tracing::warn!("local avatar model unavailable, skipping thumbnails");
            return None;
        }
    };
    let (sender, mut jobs) = mpsc::channel::<Job>(32);
    profiles.avatar.set(Queue { settings, sender }).ok()?;
    tracing::info!("local avatar classifier ready");
    Some(tokio::spawn(async move {
        let mut resume = Instant::now();
        while let Some(job) = jobs.recv().await {
            if job.reply.as_ref().is_some_and(oneshot::Sender::is_closed) || Instant::now() < resume {
                continue;
            }
            let Ok(Some(avatar)) = db.avatar_digest(job.chat, job.photo.identity()).await else {
                continue;
            };
            let now = clock.unix_seconds();
            let style = match db.avatar_style(job.chat, job.user, &avatar, now).await {
                Ok(Some(style)) => Some(style),
                Err(_) => None,
                Ok(None) => match infer(&bot, &model, &job.photo).await {
                    Ok(style) => style,
                    Err(e) => {
                        if e.code == 429 {
                            resume = Instant::now() + Duration::from_secs(e.retry_after.unwrap_or(60).clamp(1, 86400));
                        }
                        None
                    }
                },
            };
            if let (Some(episode), Some(style)) = (job.episode, style) {
                let subject = Subject {
                    chat: job.chat,
                    user: job.user,
                    episode,
                    avatar,
                };
                match db.save_avatar_style(subject, style, clock.unix_seconds()).await {
                    Ok(true) => {
                        if let Some(verifier) = verifier.upgrade() {
                            verifier.refresh_avatar_review(job.chat, job.user).await;
                        }
                    }
                    Err(_) => tracing::warn!("could not save local avatar style"),
                    Ok(false) => {}
                }
            }
            if let Some(reply) = job.reply {
                let _ = reply.send(style);
            }
        }
    }))
}

/// A follow-up is a current observation, never a replacement for a historical episode.
/// A group can collect its first control before there are any labelled votes.
pub(crate) async fn control_style(
    profiles: &ProfileQueue,
    chat: i64,
    user: i64,
    photos: &UserProfilePhotos,
) -> Option<Style> {
    let queue = profiles.avatar.get()?;
    if !enabled(&queue.settings, chat) {
        return None;
    }
    let photo = AvatarRef::from_photos(photos)?;
    let (reply, result) = oneshot::channel();
    queue
        .sender
        .try_send(Job {
            chat,
            user,
            episode: None,
            photo,
            reply: Some(reply),
        })
        .ok()?;
    timeout(Duration::from_secs(2), result).await.ok()?.ok()?
}

/// The sweep calls this only after the member qualified independently.
pub(crate) async fn sweep_hint(
    db: &Db,
    profiles: Option<&ProfileQueue>,
    chat: i64,
    user: i64,
    now: i64,
    photos: Option<&UserProfilePhotos>,
) -> Option<(i16, String)> {
    let profiles = profiles?;
    let photos = photos?;
    if !enabled(&profiles.avatar.get()?.settings, chat) || photos.total_count == 0 {
        return None;
    }
    let votes = db.avatar_votes(chat, now).await.ok()?;
    if votes.is_empty() {
        return None;
    }
    let style = control_style(profiles, chat, user, photos).await?;
    let w = weight(&votes, user, style)?;
    Some((w.points, hint(style, w)))
}

/// A review already in progress can show a cached hint without another Telegram request.
pub(crate) async fn review_hint(
    db: &Db,
    profiles: Option<&ProfileQueue>,
    chat: i64,
    user: i64,
    joined: i64,
    now: i64,
) -> Option<String> {
    let queue = profiles?.avatar.get()?;
    if !enabled(&queue.settings, chat) {
        return None;
    }
    let digest = db.join_avatar_digest(chat, user, joined, now).await.ok()??;
    let style = db.avatar_style(chat, user, &digest, now).await.ok()??;
    let votes = db.avatar_votes(chat, now).await.ok()?;
    Some(hint(style, weight(&votes, user, style)?))
}

/// Operator-only replay. Fetch at most one current photo per subject, and do not
/// download even a thumbnail unless Telegram still reports the historical ID.
pub(crate) async fn backfill(
    settings: Arc<Settings>,
    db: &Db,
    bot: Option<&Bot>,
    clock: &dyn Clock,
) -> Result<Value, Error> {
    let Some(model) = load(&settings).await? else {
        return Err(std::io::Error::other("local avatar model not enabled").into());
    };
    let subjects = db.avatar_history(settings.clone(), clock.unix_seconds(), 1024).await?;
    let eligible = subjects.len();
    let Some(bot) = bot else {
        return Ok(json!({"apply":false,"eligible":eligible}));
    };
    let (mut checked, mut saved, mut unavailable, mut changed, mut uncertain, mut stale) = (0, 0, 0, 0, 0, 0);
    let mut retry_after = None;
    for subject in subjects {
        if !enabled(&settings, subject.chat) {
            continue;
        }
        if checked > 0 {
            sleep(Duration::from_millis(1100)).await;
        }
        checked += 1;
        let photo = match timeout(Duration::from_secs(8), bot.profile_photos(subject.user)).await {
            Ok(Ok(photos)) => AvatarRef::from_photos(&photos),
            Ok(Err(e)) if e.code == 429 => {
                retry_after = Some(e.retry_after.unwrap_or(60));
                break;
            }
            _ => None,
        };
        let Some(photo) = photo else {
            unavailable += 1;
            continue;
        };
        if db.avatar_digest(subject.chat, photo.identity()).await?.as_ref() != Some(&subject.avatar) {
            changed += 1;
            continue;
        }
        match infer(bot, &model, &photo).await {
            Ok(Some(style)) => {
                if db.save_avatar_style(subject, style, clock.unix_seconds()).await? {
                    saved += 1;
                } else {
                    stale += 1;
                }
            }
            Ok(None) => uncertain += 1,
            Err(e) if e.code == 429 => {
                retry_after = Some(e.retry_after.unwrap_or(60));
                break;
            }
            Err(_) => unavailable += 1,
        }
    }
    Ok(json!({"apply":true,"eligible":eligible,"checked":checked,"saved":saved,
        "unavailable":unavailable,"changed":changed,"uncertain":uncertain,"stale":stale,"retry_after":retry_after}))
}
