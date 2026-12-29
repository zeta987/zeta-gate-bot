//! Background mining for literal, episode feature, and join rules.

#[cfg(test)]
mod join_tests;
mod responses;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

use crate::bot::texts;
use crate::clock::Clock;
use crate::config::Settings;
use crate::db::learner::{Example, Proposal};
use crate::db::{Db, DbError};
use crate::feature_rules;
use crate::gate::verifier::JoinLanguageCounter;
use crate::join_rules;
use crate::learner_features::{self, ProfileQueue};
use crate::spam::learned::{Matcher, Pattern, PatternError, ad_categories, canonical, lexicon_terms};
use crate::tg::Bot;
use crate::tg::types::{ReplyParameters, SendMessageOptions};

use responses::{Output, Responses};

const DAY: i64 = 86_400;
const PROPOSALS: usize = 5;
const REQUEST_EXAMPLES: usize = 60;

static LEXICON: LazyLock<std::collections::BTreeMap<&str, Vec<String>>> = LazyLock::new(lexicon_terms);
static HARD_NEGATIVES: LazyLock<Vec<String>> = LazyLock::new(|| {
    include_str!("../../data/learner_hard_negatives.txt")
        .lines()
        .map(|line| serde_json::from_str::<String>(line).expect("embedded hard-negative JSON line"))
        .collect()
});
static HARD_VIEWS: LazyLock<Vec<String>> =
    LazyLock::new(|| HARD_NEGATIVES.iter().map(|text| canonical(text)).collect());

#[derive(Debug, Clone, Copy)]
pub(crate) struct Reply {
    pub message_id: i64,
    pub thread_id: Option<i64>,
}

impl Reply {
    pub(crate) fn options(self) -> SendMessageOptions<'static> {
        SendMessageOptions {
            message_thread_id: self.thread_id,
            reply_parameters: Some(ReplyParameters {
                message_id: self.message_id,
                allow_sending_without_reply: Some(true),
            }),
            reply_markup: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Trigger {
    Scheduled,
    Manual(Reply),
}

struct Service {
    settings: Arc<Settings>,
    db: Db,
    clock: Arc<dyn Clock>,
    bot: Bot,
    api: Option<Responses>,
    chat: i64,
    profile_queue: Option<Arc<ProfileQueue>>,
    join_language: Arc<JoinLanguageCounter>,
}

pub(crate) fn launch(
    settings: Arc<Settings>,
    db: Db,
    clock: Arc<dyn Clock>,
    bot: Bot,
    base_url: &str,
    profile_queue: Option<Arc<ProfileQueue>>,
    join_language: Arc<JoinLanguageCounter>,
) -> Option<(mpsc::Sender<Trigger>, tokio::task::JoinHandle<()>)> {
    let api = settings
        .learner_credentials()
        .and_then(|(_, key)| Responses::connect(base_url, key));
    if settings.learner_on && api.is_none() {
        tracing::warn!("learner phrase and feature proposals disabled: missing or invalid provider configuration");
    }
    if !settings.learner_on {
        return None;
    }
    let chat = settings.admin_chat_id.unwrap_or_default();
    let service = Service {
        settings,
        db,
        clock,
        bot,
        api,
        chat,
        profile_queue,
        join_language,
    };
    let (send, recv) = mpsc::channel(1);
    Some((send.clone(), tokio::spawn(service.run(send, recv))))
}

pub(crate) const OPENAI_BASE_URL: &str = responses::BASE_URL;

#[derive(Default)]
pub(crate) struct Diagnostics {
    pub positives: usize,
    pub senders: usize,
    pub received: usize,
    pub validity: usize,
    pub stoplist: usize,
    pub duplicate: usize,
    pub support: usize,
    pub negative: usize,
    pub hard_negative: usize,
    pub offered: usize,
    pub profile_queue_dropped: u64,
    pub api: String,
    pub features: Option<feature_rules::Diagnostics>,
}

pub(crate) fn since(settings: &Settings, now: i64) -> i64 {
    now.saturating_sub(settings.learner_lookback_days * DAY)
}

pub(crate) async fn check_join_rule_lifecycle(settings: &Arc<Settings>, db: &Db, bot: &Bot, now: i64, force: bool) {
    match db.advance_join_rule_lifecycle(settings.clone(), now, force).await {
        Ok(changes) => {
            if let Some(chat) = settings.admin_chat_id.filter(|&chat| chat != 0) {
                for id in changes.idle {
                    let text = texts::join_rule_idle(id);
                    if let Err(error) = bot.send_plain_message(chat, &text, Default::default()).await {
                        tracing::warn!(rule_id = id, code = error.code, "could not announce idle join rule");
                    }
                }
                for rule in changes.activated {
                    let label = rule.rule.label();
                    let text = texts::join_rule_activated(
                        rule.id,
                        &label,
                        rule.hits,
                        rule.removed,
                        rule.mature_passers,
                        rule.floors,
                    );
                    if let Err(error) = bot.send_plain_message(chat, &text, Default::default()).await {
                        tracing::warn!(
                            rule_id = rule.id,
                            code = error.code,
                            "could not announce active join rule"
                        );
                    }
                }
            }
        }
        Err(error) => tracing::warn!(%error, "could not check join-rule activation"),
    }
}

fn counts(examples: &[Example]) -> (usize, usize) {
    let positives = examples.iter().filter(|example| example.positive);
    (
        positives.clone().count(),
        positives.map(|example| example.user_id).collect::<HashSet<_>>().len(),
    )
}

impl Service {
    async fn run(self, sender: mpsc::Sender<Trigger>, mut receive: mpsc::Receiver<Trigger>) {
        if self.api.is_some()
            && let Err(error) = self.db.learner_recover().await
        {
            tracing::warn!(%error,"could not recover learner runs");
        }
        let mining = Mutex::new(());
        tokio::join!(self.tick(&sender, &mining), self.receive(&mut receive, &mining));
    }

    async fn tick(&self, sender: &mpsc::Sender<Trigger>, mining: &Mutex<()>) {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut reported_join_drops = 0;
        loop {
            tick.tick().await;
            if self.settings.join_rule_learning()
                && let Err(error) = self
                    .db
                    .sample_join_activity(self.settings.clone(), self.clock.unix_seconds())
                    .await
            {
                tracing::warn!(%error, "could not sample join activity");
            }
            self.try_mine_join_rules(mining).await;
            if let Some(queue) = &self.profile_queue {
                let join_dropped = queue.join_dropped();
                if join_dropped != reported_join_drops {
                    tracing::debug!(join_dropped, "learner join profile lookups dropped");
                    reported_join_drops = join_dropped;
                }
                if let Err(error) = queue
                    .sample(&self.db, self.settings.clone(), self.clock.unix_seconds())
                    .await
                {
                    tracing::warn!(%error, "could not select trusted learner profile sample");
                }
            }
            if self.api.is_some() {
                let _ = sender.try_send(Trigger::Scheduled);
            }
        }
    }

    async fn receive(&self, receive: &mut mpsc::Receiver<Trigger>, mining: &Mutex<()>) {
        while let Some(trigger) = receive.recv().await {
            let reply = match trigger {
                Trigger::Scheduled => None,
                Trigger::Manual(reply) => {
                    self.try_mine_join_rules(mining).await;
                    Some(reply)
                }
            };
            let mut diagnostics = Diagnostics::default();
            if let Err(error) = self.propose(reply.is_some(), &mut diagnostics).await {
                diagnostics.api = "error（學習作業失敗）".into();
                tracing::warn!(%error, "learner run failed");
            }
            if let Some(reply) = reply {
                let now = self.clock.unix_seconds();
                diagnostics.profile_queue_dropped = self.profile_queue.as_ref().map_or(0, |queue| queue.dropped());
                let mut text = texts::learner_diagnostics(self.settings.learner_min_senders, &diagnostics);
                insert_join_language_line(&mut text, self.join_language.snapshot());
                learner_features::append_lookup_counts(&self.db, now, &mut text).await;
                if let Some(features) = &diagnostics.features {
                    features.append(&mut text);
                }
                let markup =
                    append_diagnostics_stats(&self.db, &self.settings, now, &mut text, diagnostics.offered == 0).await;
                send_diagnostics(&self.bot, self.chat, reply, &text, &markup).await;
            }
        }
    }

    async fn try_mine_join_rules(&self, mining: &Mutex<()>) {
        if self.settings.join_rule_learning() {
            let result = {
                let _guard = mining.lock().await;
                self.mine_join_rules().await
            };
            match result {
                Ok(created) if self.chat != 0 => {
                    for rule in created {
                        let text = texts::join_rule_announcement(rule.id, &rule.proposal);
                        if let Err(error) = self.bot.send_plain_message(self.chat, &text, Default::default()).await {
                            tracing::warn!(
                                rule_id = rule.id,
                                code = error.code,
                                "could not announce shadow join rule"
                            );
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "could not mine join rules"),
            }
            check_join_rule_lifecycle(&self.settings, &self.db, &self.bot, self.clock.unix_seconds(), false).await;
        }
    }

    async fn mine_join_rules(&self) -> Result<Vec<crate::db::join_rules::NewRule>, DbError> {
        let now = self.clock.unix_seconds();
        if !self.db.claim_join_rule_check(now).await? {
            return Ok(Vec::new());
        }
        let state = self.db.join_rule_mining_state().await?;
        let inputs = self
            .db
            .join_rule_inputs(self.settings.clone(), since(&self.settings, now), now)
            .await?;
        if state.is_some_and(|state| inputs.fingerprint == state.fingerprint) {
            return Ok(Vec::new());
        }
        let fingerprint = inputs.fingerprint;
        let cutoff = self.settings.learner_new_account_id_cutoff;
        let (proposals, diagnostics) = tokio::task::spawn_blocking(move || {
            join_rules::mine(
                &inputs.episodes,
                cutoff,
                &inputs.existing,
                &inputs.stored,
                &inputs.activity,
            )
        })
        .await?;
        self.db
            .finish_join_rule_mining(proposals, now, fingerprint, diagnostics)
            .await
    }

    async fn propose(&self, manual: bool, diagnostics: &mut Diagnostics) -> Result<(), DbError> {
        let now = self.clock.unix_seconds();
        if self.api.is_none() {
            if manual {
                diagnostics.api = "—".into();
                let (_, examples) = self.db.learner_examples(since(&self.settings, now)).await?;
                (diagnostics.positives, diagnostics.senders) = counts(&examples);
            }
            return Ok(());
        }
        let interval = (!manual).then_some(self.settings.learner_interval_hours * 3600);
        let Some((run, last_positive)) = self.db.learner_begin_run(self.chat, now, interval).await? else {
            if manual {
                diagnostics.api = "skipped（已有學習作業在執行）".into();
                let (_, examples) = self.db.learner_examples(since(&self.settings, now)).await?;
                (diagnostics.positives, diagnostics.senders) = counts(&examples);
            }
            return Ok(());
        };
        let outcome = self.generate(now, manual, last_positive, diagnostics).await;
        let (watermark, summary, proposals) = match outcome {
            Ok(value) => value,
            Err(error) => {
                self.db
                    .learner_finish_run(run, None, String::new(), Vec::new(), Vec::new(), now)
                    .await?;
                return Err(error);
            }
        };
        let features = match self.generate_features(now, diagnostics).await {
            Ok(features) => features,
            Err(error) => {
                tracing::warn!(%error, "could not mine learner feature rules");
                diagnostics.features.get_or_insert_default().api = Some("error（無法統計特徵規則）".into());
                Vec::new()
            }
        };
        let watermark = if features.is_empty() {
            watermark
        } else {
            watermark.or(Some(last_positive))
        };
        let rendered = if proposals.is_empty() && features.is_empty() {
            String::new()
        } else {
            let metrics = self.db.learner_metrics(now).await?;
            let accounts = digest_accounts(&self.db, &self.settings, now).await;
            let mut text = texts::learner_digest(
                &summary,
                &proposals,
                &features,
                &metrics,
                accounts.evidence,
                accounts.controls,
                accounts.join_profiles,
            );
            insert_join_language_line(&mut text, self.join_language.snapshot());
            // An edited digest can append status for up to eight candidates.
            learner_features::append_stats(&self.db, &self.settings, now, &mut text, 4096 - 192).await;
            text
        };
        if let Some(digest) = self
            .db
            .learner_finish_run(run, watermark, rendered, proposals, features, now)
            .await?
            && !digest.candidates.is_empty()
            && let Some(watermark) = watermark
        {
            let markup = crate::bot::learner_digest_markup(&digest);
            let sent = match self
                .bot
                .send_plain_message(
                    self.chat,
                    &digest.rendered,
                    SendMessageOptions {
                        reply_markup: Some(&markup),
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(message) if message.message_id != 0 => Some((message.message_id, watermark)),
                Ok(_) => {
                    tracing::warn!("learner digest response had no message id");
                    None
                }
                Err(error) => {
                    tracing::warn!(error = %error.code, "could not send learner digest");
                    None
                }
            };
            if self.db.learner_finish_delivery(run, self.chat, sent).await? {
                diagnostics.offered = digest.candidates.len();
            }
        }
        Ok(())
    }

    async fn generate(
        &self,
        now: i64,
        manual: bool,
        last_positive: i64,
        diagnostics: &mut Diagnostics,
    ) -> Result<(Option<i64>, String, Vec<Proposal>), DbError> {
        let (_, examples) = self.db.learner_examples(since(&self.settings, now)).await?;
        (diagnostics.positives, diagnostics.senders) = counts(&examples);
        let watermark = examples
            .iter()
            .filter(|example| example.positive)
            .map(|example| example.id)
            .max()
            .unwrap_or(last_positive);
        if diagnostics.positives == 0 || !manual && watermark <= last_positive {
            diagnostics.api = "skipped（沒有新的正樣本）".into();
            return Ok((Some(last_positive), String::new(), Vec::new()));
        }
        let rules = self.db.learner_patterns(now).await?;
        let timeout = Duration::from_millis(self.settings.learner_timeout_ms as u64);
        let result = self
            .api
            .as_ref()
            .expect("configured phrase proposer")
            .ask(
                &self.db,
                self.clock.as_ref(),
                self.settings.learner_daily_calls,
                timeout,
                &examples,
                &rules,
            )
            .await;
        let output = match result {
            Ok(output) => output,
            Err(error) => {
                diagnostics.api = error.diagnostic();
                return Ok((None, String::new(), Vec::new()));
            }
        };
        diagnostics.api = "ok".into();
        let minimum = self.settings.learner_min_senders;
        let (_, examples) = self.db.learner_examples(since(&self.settings, now)).await?;
        match tokio::task::spawn_blocking(move || validate(output, &examples, &rules, minimum)).await {
            Ok((summary, proposals, drops)) => {
                *diagnostics = Diagnostics {
                    positives: diagnostics.positives,
                    senders: diagnostics.senders,
                    api: "ok".into(),
                    ..drops
                };
                Ok((Some(watermark), summary, proposals))
            }
            Err(error) => {
                tracing::warn!(%error,"learner proposal validation failed");
                diagnostics.api = "error（無法驗證提案）".into();
                Ok((None, String::new(), Vec::new()))
            }
        }
    }

    async fn generate_features(
        &self,
        now: i64,
        diagnostics: &mut Diagnostics,
    ) -> Result<Vec<feature_rules::Proposal>, DbError> {
        let episodes = self
            .db
            .feature_episodes_for_settings(self.settings.clone(), now)
            .await?;
        let existing = self.db.existing_features().await?;
        let (candidates, mut info) =
            tokio::task::spawn_blocking(move || feature_rules::mine(episodes, existing)).await?;
        let proposals = if candidates.is_empty() {
            Vec::new()
        } else {
            match self
                .api
                .as_ref()
                .expect("configured feature proposer")
                .ask_features(
                    &self.db,
                    self.clock.as_ref(),
                    self.settings.learner_daily_calls,
                    Duration::from_millis(self.settings.learner_timeout_ms as u64),
                    candidates,
                )
                .await
            {
                Ok(proposals) => {
                    info.api = Some(format!("ok（選出 {} 項）", proposals.len()));
                    proposals
                }
                Err(error) => {
                    info.api = Some(error.diagnostic());
                    Vec::new()
                }
            }
        };
        diagnostics.features = Some(info);
        Ok(proposals)
    }
}

fn payload(examples: &[&Example], rules: &[(Pattern, String)]) -> Value {
    let positives: Vec<_> = examples.iter().enumerate()
        .map(|(index, example)| json!({"ref":format!("ex{:02}",index+1),"text":example.text.chars().take(400).collect::<String>()}))
        .collect();
    let counterexamples: Vec<_> = (0..40.min(HARD_NEGATIVES.len()))
        .map(|index| &HARD_NEGATIVES[index * HARD_NEGATIVES.len() / 40])
        .collect();
    let rules: Vec<_> = rules
        .iter()
        .filter(|(_, state)| state != "older_rejected")
        .map(|(pattern, state)| json!({"pattern":pattern,"state":state}))
        .collect();
    json!({"positives":positives,"corpus_counterexamples":counterexamples,"lexicon":*LEXICON,"learned_rules":rules})
}

fn validate(
    output: Output,
    examples: &[Example],
    rules: &[(Pattern, String)],
    minimum: usize,
) -> (String, Vec<Proposal>, Diagnostics) {
    let known: HashSet<_> = rules.iter().map(|(pattern, _)| pattern.clone()).collect();
    let lexicon: HashSet<&str> = LEXICON.values().flatten().map(String::as_str).collect();
    let mut seen = HashSet::new();
    let mut diagnostics = Diagnostics {
        received: output.proposals.len(),
        ..Default::default()
    };
    let mut offers = Vec::new();
    for (index, mut raw) in output.proposals.into_iter().enumerate() {
        if index >= PROPOSALS || raw.supporting_refs.len() > 10 || !ad_categories().any(|name| name == raw.category) {
            diagnostics.validity += 1;
            continue;
        }
        let pattern = match raw.literal().ok_or(PatternError::Validity).and_then(Pattern::validate) {
            Ok(pattern) => pattern,
            Err(PatternError::Stoplist) => {
                diagnostics.stoplist += 1;
                continue;
            }
            Err(PatternError::Validity) => {
                diagnostics.validity += 1;
                continue;
            }
        };
        if matches!(&pattern, Pattern::Term { term } if lexicon.contains(term.as_str()))
            || known.contains(&pattern)
            || !seen.insert(pattern.clone())
        {
            diagnostics.duplicate += 1;
            continue;
        }
        let matcher = Matcher::new([(0, pattern.clone())]);
        let mut positives = 0;
        let mut senders = HashSet::new();
        let mut chats = HashSet::new();
        for example in examples.iter().filter(|example| example.positive) {
            if !matcher.hits(&example.text).is_empty() {
                positives += 1;
                senders.insert(example.user_id);
                chats.insert(example.chat_id);
            }
        }
        if senders.len() < minimum {
            diagnostics.support += 1;
            continue;
        }
        if let Some(veto) = veto(&matcher, examples) {
            match veto {
                Veto::Negative => diagnostics.negative += 1,
                Veto::HardNegative => diagnostics.hard_negative += 1,
            }
            continue;
        }
        offers.push(Proposal {
            pattern,
            category: raw.category,
            rationale: raw.rationale_zh_tw.chars().take(120).collect(),
            positives,
            senders: senders.len() as i64,
            chats: chats.len() as i64,
        });
    }
    (output.summary_zh_tw.chars().take(160).collect(), offers, diagnostics)
}

enum Veto {
    Negative,
    HardNegative,
}

fn veto(matcher: &Matcher, examples: &[Example]) -> Option<Veto> {
    if examples
        .iter()
        .any(|example| !example.positive && !matcher.hits(&example.text).is_empty())
    {
        Some(Veto::Negative)
    } else if HARD_VIEWS.iter().any(|text| !matcher.hits(text).is_empty()) {
        Some(Veto::HardNegative)
    } else {
        None
    }
}

pub(crate) fn recheck(pattern: Pattern, examples: &[Example]) -> bool {
    veto(&Matcher::new([(0, pattern)]), examples).is_none()
}

pub(crate) fn excerpts(pattern: Pattern, examples: Vec<Example>) -> Vec<String> {
    let matcher = Matcher::new([(0, pattern)]);
    examples
        .into_iter()
        .filter(|example| example.positive && !matcher.hits(&example.text).is_empty())
        .take(3)
        .map(|example| example.text)
        .collect()
}

fn insert_join_language_line(text: &mut String, (with, total): (u64, u64)) {
    let line = format!("\n入群更新附帶語言：{with}/{total}（自啟動以來）");
    match text.find('\n') {
        Some(pos) => text.insert_str(pos, &line),
        None => text.push_str(&line),
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct BusyMetrics {
    pub profile_queue_dropped: u64,
    pub join_language: (u64, u64),
}

pub(crate) async fn busy(
    bot: &Bot,
    db: &Db,
    settings: &Arc<Settings>,
    chat: i64,
    reply: Reply,
    now: i64,
    metrics: BusyMetrics,
) {
    let mut diagnostics = Diagnostics {
        api: "skipped（已有學習請求在排隊）".into(),
        profile_queue_dropped: metrics.profile_queue_dropped,
        ..Default::default()
    };
    match db.learner_examples(since(settings, now)).await {
        Ok((_, examples)) => (diagnostics.positives, diagnostics.senders) = counts(&examples),
        Err(error) => tracing::warn!(%error, "could not count learner examples for diagnostics"),
    }
    let mut text = texts::learner_diagnostics(settings.learner_min_senders, &diagnostics);
    insert_join_language_line(&mut text, metrics.join_language);
    learner_features::append_lookup_counts(db, now, &mut text).await;
    let markup = append_diagnostics_stats(db, settings, now, &mut text, true).await;
    send_diagnostics(bot, chat, reply, &text, &markup).await;
}

struct DigestAccounts {
    evidence: [usize; 4],
    controls: [usize; 3],
    join_profiles: [usize; 2],
}

async fn digest_accounts(db: &Db, settings: &Arc<Settings>, now: i64) -> DigestAccounts {
    let (evidence, controls, join_profiles) = tokio::join!(
        db.feature_evidence_accounts(settings.clone(), now),
        db.feature_control_accounts(settings.clone(), now),
        db.learner_join_profile_accounts(settings.clone(), now),
    );
    DigestAccounts {
        evidence: evidence.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not count learner evidence accounts");
            [0; 4]
        }),
        controls: controls.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not count learner control accounts");
            [0; 3]
        }),
        join_profiles: join_profiles.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not count learner join profile lookups");
            [0; 2]
        }),
    }
}

async fn append_diagnostics_stats(
    db: &Db,
    settings: &Arc<Settings>,
    now: i64,
    text: &mut String,
    include_chats: bool,
) -> crate::tg::types::InlineKeyboardMarkup {
    use std::fmt::Write;

    let mut markup = crate::tg::types::InlineKeyboardMarkup::default();
    let accounts = digest_accounts(db, settings, now).await;
    texts::append_learner_evidence(text, accounts.evidence);
    texts::append_learner_control_accounts(text, accounts.controls);
    texts::append_learner_join_profiles(text, accounts.join_profiles);
    if settings.join_rule_learning() {
        let (shadow, state, rules, activation) = tokio::join!(
            db.shadow_join_rule_count(),
            db.join_rule_mining_state(),
            db.join_rule_page(0, 5),
            db.join_rule_activation_status(),
        );
        let shadow = shadow.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not count shadow join rules");
            0
        });
        let diagnostics = state
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not read join-rule diagnostics");
                None
            })
            .map_or_else(join_rules::Diagnostics::default, |state| state.diagnostics);
        text.push_str(&texts::join_rules_diagnostics(shadow, &diagnostics));
        let rules = rules.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read join rules for diagnostics");
            Vec::new()
        });
        let activation = activation.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read join-rule activation diagnostics");
            Vec::new()
        });
        if !rules.is_empty() && settings.join_rules == crate::config::JoinRulesMode::Shadow {
            text.push_str("\nJOIN_RULES=shadow");
        }
        for rule in rules {
            let mut entry = String::new();
            texts::join_rule_list_entry(&mut entry, &rule);
            if let Some(status) = activation.iter().find(|status| status.id == rule.id) {
                let blockers = status.blocking_reasons().collect::<Vec<_>>().join(", ");
                let _ = write!(
                    entry,
                    "\nshadow_age={}s | hits={} | removed={} | mature_passers={} | matching_controls={} | blocked=[{blockers}]",
                    status.shadow_age, status.hits, status.removed, status.mature_passers, status.matching_controls,
                );
                if status.rule.emoji.is_some() {
                    let _ = write!(
                        entry,
                        " | required_baseline={} | required_mature={} | required_shadow_hits={}",
                        status.floors.baseline,
                        status.floors.mature,
                        status.floors.shadow_accounts()
                    );
                }
            }
            if text.encode_utf16().count() + entry.encode_utf16().count() > 4096 {
                break;
            }
            text.push_str(&entry);
            crate::bot::append_join_rule_buttons(&mut markup.inline_keyboard, &rule);
        }
    }
    if include_chats {
        learner_features::append_stats(db, settings, now, text, 4096).await;
    }
    markup
}

async fn send_diagnostics(
    bot: &Bot,
    chat: i64,
    reply: Reply,
    text: &str,
    markup: &crate::tg::types::InlineKeyboardMarkup,
) {
    let options = SendMessageOptions {
        reply_markup: (!markup.inline_keyboard.is_empty()).then_some(markup),
        ..reply.options()
    };
    if let Err(error) = bot.send_plain_message(chat, text, options).await {
        tracing::warn!(error = %error.code, "could not send learner diagnostics");
    }
}
