//! The member lock covers assessment, the one-shot ban and reconciliation. A ban
//! intent is deliberately outside ACTIVE so a crash cannot turn it into a strike.

use std::time::Duration;

use tokio::time::timeout;

use super::{
    Chat, ChatMember, ChatMemberUpdated, DbError, NewSession, Session, TgError, Transition, User, Verifier,
    VerifierError, is_verification_mute, random_token, safe, texts, user_name,
};
use crate::model::Authored;
use crate::spam;

pub(super) const PENDING: &str = "profile_ban_pending";
const CHECK_TIMEOUT: Duration = Duration::from_secs(4);
const RECHECK_SECS: i64 = 30;
const DENIED: &str = "profile_denylist";

enum Decision {
    Verify,
    Changed,
    Ban,
}

fn muted(member: &ChatMember) -> bool {
    member.is_member && member.raw["can_send_messages"] == false && is_verification_mute(member)
}

impl Verifier {
    async fn assess_join_profile(&self, chat: &Chat, user: &User, at: i64) -> Result<Decision, DbError> {
        let (group, id) = (chat.id, user.id);
        if self.db.join_rule_exempt(group, id, at).await? {
            return Ok(Decision::Verify);
        }
        let Ok(profile) = self.bot.profile_chat(id).await else {
            return Ok(Decision::Verify);
        };
        let Some(bio) = profile.bio.filter(|s| !s.trim().is_empty()) else {
            return Ok(Decision::Verify);
        };
        if profile.id != id || profile.kind != "private" {
            return Ok(Decision::Verify);
        }
        let prepared = spam::prepare(&Authored {
            text: bio,
            ..Default::default()
        });
        let denied: Vec<_> = prepared
            .destinations
            .iter()
            .filter(|d| {
                matches!(d.kind, spam::DestKind::Handle | spam::DestKind::Tme)
                    && self.settings.denied_bio_destination(group, &d.value)
            })
            .collect();
        if denied.is_empty() {
            return Ok(Decision::Verify);
        }
        // Bypass cached administrator checks. Never let a lost permission or a
        // release during the lookup turn into a ban.
        let (rights, live) = tokio::join!(
            self.bot.get_chat_member(group, self.bot.id),
            self.bot.get_chat_member(group, id)
        );
        let Ok(member) = live else { return Ok(Decision::Verify) };
        if member.user.id != id || member.user.is_bot || member.user.raw["is_bot"] != false {
            return Ok(Decision::Verify);
        }
        match member.status.as_str() {
            "restricted" if member.raw["is_member"].as_bool().is_none() => return Ok(Decision::Verify),
            "restricted" if member.is_member && is_verification_mute(&member) => {}
            "member" | "restricted" | "administrator" | "creator" | "left" | "kicked" => return Ok(Decision::Changed),
            _ => return Ok(Decision::Verify),
        }
        if !muted(&member)
            || !rights
                .is_ok_and(|me| me.user.id == self.bot.id && me.status == "administrator" && me.can_restrict_members)
            || self.db.join_rule_exempt(group, id, at).await?
        {
            return Ok(Decision::Verify);
        }
        let allowed = ["botfather", "stickers", "gif", "vote", &self.bot.username]
            .into_iter()
            .chain(chat.username.as_deref())
            .chain(user.username.as_deref())
            .chain(profile.username.as_deref())
            .chain(
                profile.raw["active_usernames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str()),
            )
            .map(|s| s.trim_start_matches('@').to_ascii_lowercase())
            .collect();
        let registry = self
            .db
            .registry_snapshot(group, &prepared, allowed, self.clock.unix_seconds(), None)
            .await?;
        if denied.into_iter().any(|destination| !registry.exempts(destination)) {
            return Ok(Decision::Ban);
        }
        Ok(Decision::Verify)
    }

    /// True when the member no longer needs a gate prompt, or a pending
    /// one-shot ban owns it until Telegram can confirm the result.
    pub(crate) async fn apply_profile_gate(
        &self,
        chat: &Chat,
        user: &User,
        at: i64,
        restore: Option<&str>,
        gate: Option<&Session>,
    ) -> Result<bool, VerifierError> {
        match timeout(CHECK_TIMEOUT, self.assess_join_profile(chat, user, at)).await {
            Ok(Ok(Decision::Verify)) | Err(_) => return Ok(false),
            Ok(Ok(Decision::Changed)) => {
                if let Some(gate) = gate {
                    self.db
                        .transition(
                            &gate.sid,
                            super::transition_at("cancelled", self.clock.unix_seconds(), "profile_changed"),
                        )
                        .await?;
                    self.delete_prompt(gate).await;
                }
                return Ok(true);
            }
            Ok(Err(error)) => {
                tracing::warn!(chat_id=chat.id, user_id=user.id, %error, "profile gate unavailable");
                return Ok(false);
            }
            Ok(Ok(Decision::Ban)) => {}
        }
        let (group, id) = (chat.id, user.id);
        let sid = match gate {
            Some(gate) => gate.sid.clone(),
            None => random_token::<18>()?,
        };
        let name = user_name(user);
        {
            let state = self.raid_chat(group);
            let _joins = state.joins.lock().await;
            if self.db.active_raid(group).await?.is_some() {
                return Ok(false);
            }
            let intent = NewSession {
                sid: &sid,
                kind: "direct",
                chat_id: group,
                chat_title: chat.title.as_deref().unwrap_or_default(),
                user_id: id,
                user_name: &name,
                now: at,
                expires_at: self.clock.unix_seconds().saturating_add(RECHECK_SECS),
                query_id: None,
                user_chat_id: None,
                restore_perms: restore,
            };
            if gate.is_some() {
                if !self
                    .db
                    .claim_profile_gate(&sid, at, self.clock.unix_seconds(), intent.expires_at)
                    .await?
                {
                    return Ok(false);
                }
            } else if let Err(error) = self.db.create_session_with_reason(intent, PENDING, Some(DENIED)).await {
                tracing::warn!(chat_id=group, user_id=id, %error, "profile ban intent unavailable");
                return Ok(false);
            }
        }
        match self.bot.ban_and_revoke(group, id).await {
            Ok(true) => {}
            Ok(false)
            | Err(TgError {
                code: 400 | 403 | 429, ..
            }) => {
                if let Some(gate) = gate {
                    self.db
                        .resume_profile_gate(&sid, gate.created_at, gate.expires_at, false)
                        .await?;
                } else {
                    self.finish_profile_intent(&sid, "cancelled", "profile_ban_refused")
                        .await?;
                }
                return Ok(false);
            }
            Err(_) => {
                if let Some(gate) = gate {
                    self.delete_prompt(gate).await;
                }
                self.profile_notice(group, id, false).await;
                // Membership can prove a ban exists but cannot identify who issued it.
                if self.bot.get_chat_member(group, id).await.is_ok_and(|m| {
                    m.user.id == id && m.user.raw["is_bot"] == false && m.status == "kicked" && m.until_date == Some(0)
                }) {
                    self.finish_profile_intent(&sid, "cancelled", "profile_ban_unattributed")
                        .await?;
                }
                return Ok(true);
            }
        }
        if let Some(gate) = gate {
            self.delete_prompt(gate).await;
        }
        self.confirm_profile_ban(&sid, group, user, at).await?;
        Ok(true)
    }

    async fn profile_notice(&self, group: i64, id: i64, confirmed: bool) {
        if let Some(admin) = self
            .settings
            .admin_chat_id
            .filter(|&admin| admin != 0 && admin != group)
        {
            let text = texts::profile_decision_notice(group, id, confirmed);
            safe(
                self.bot.send_message(admin, &text, Default::default()),
                "profile ban notice",
            )
            .await;
        }
    }

    async fn finish_profile_intent(&self, sid: &str, status: &str, reason: &str) -> Result<(), DbError> {
        self.db
            .transition(
                sid,
                Transition {
                    allowed_from: &[PENDING],
                    ..super::transition_at(status, self.clock.unix_seconds(), reason)
                },
            )
            .await?;
        Ok(())
    }

    async fn confirm_profile_ban(&self, sid: &str, chat: i64, user: &User, at: i64) -> Result<(), DbError> {
        self.db
            .record_ban(
                chat,
                user.id,
                &user_name(user),
                user.username.as_deref(),
                self.clock.unix_seconds(),
                None,
            )
            .await?;
        self.finish_profile_intent(sid, "failed", DENIED).await?;
        self.profile_notice(chat, user.id, true).await;
        let posts = self.db.user_messages(chat, user.id, at, 100).await?;
        if !posts.is_empty() && safe(self.bot.delete_messages(chat, &posts), "purge profile spam").await == Some(true) {
            self.db.forget_messages(chat, &posts).await?;
        }
        Ok(())
    }

    /// Never attribute a later human ban to a pending API call. A later join
    /// also owns its own mute, even if the permissions happen to be identical.
    pub(crate) async fn observe_profile_event(
        &self,
        event: &ChatMemberUpdated,
        joining: bool,
    ) -> Result<bool, DbError> {
        let (chat, user) = (event.chat.id, event.new_chat_member.user.id);
        if !joining && (event.from.id == self.bot.id || event.old_chat_member.user.id != user) {
            return Ok(false);
        }
        let Some(last) = self.db.last_session(chat, user).await? else {
            return Ok(false);
        };
        if joining
            && event.date <= last.created_at
            && (last.status == PENDING || matches!(last.reason.as_deref(), Some("profile_ban_unconfirmed" | DENIED)))
        {
            return Ok(true);
        }
        if last.status == PENDING && event.date >= last.created_at {
            self.finish_profile_intent(&last.sid, "cancelled", "profile_ban_superseded")
                .await?;
        }
        Ok(false)
    }

    pub(super) async fn reconcile_profile_ban(&self, intent: &Session) -> Result<(), DbError> {
        let (chat, user, sid) = (intent.chat_id, intent.user_id, &intent.sid);
        let Some(latest) = self.db.last_session(chat, user).await? else {
            return Ok(());
        };
        if latest.sid != *sid || !self.settings.chat_allowed(chat) {
            return self
                .finish_profile_intent(sid, "cancelled", "profile_ban_superseded")
                .await;
        }
        let now = self.clock.unix_seconds();
        if latest.status != PENDING || latest.expires_at > now {
            return Ok(());
        }
        self.db
            .transition(
                sid,
                Transition {
                    allowed_from: &[PENDING],
                    expires_at: Some(now.saturating_add(RECHECK_SECS)),
                    ..Transition::to(PENDING)
                },
            )
            .await?;
        let Ok(member) = self.bot.get_chat_member(chat, user).await else {
            return Ok(());
        };
        if member.user.id != user || member.user.is_bot || member.user.raw["is_bot"] != false {
            return Ok(());
        }
        if member.status == "kicked" && member.until_date == Some(0) {
            return self
                .finish_profile_intent(sid, "cancelled", "profile_ban_unattributed")
                .await;
        }
        if !muted(&member) {
            if matches!(
                member.status.as_str(),
                "member" | "left" | "creator" | "administrator" | "restricted"
            ) || member.status == "kicked" && member.until_date.is_some_and(|until| until > 0)
            {
                self.finish_profile_intent(sid, "cancelled", "profile_ban_superseded")
                    .await?;
            }
            return Ok(());
        }
        if self.db.get_member(chat, user).await?.and_then(|m| m.joined_at) != Some(intent.created_at) {
            return self
                .finish_profile_intent(sid, "cancelled", "profile_ban_superseded")
                .await;
        }
        {
            let state = self.raid_chat(chat);
            let _joins = state.joins.lock().await;
            if self.db.active_raid(chat).await?.is_some() {
                return Ok(());
            }
            let now = self.clock.unix_seconds();
            if !self
                .db
                .resume_profile_gate(sid, now, now.saturating_add(self.settings.verify_timeout), true)
                .await?
            {
                return Ok(());
            }
        }
        self.send_direct_prompt(chat, user, &intent.user_name, sid, member.user.language_code.as_deref())
            .await
    }
}
