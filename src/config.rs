//! Environment settings shared by the bot, gate and moderation layers.

use std::collections::{BTreeMap, BTreeSet};
use std::{env, fmt};

use ipnet::IpNet;
use thiserror::Error;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use crate::gate::netutil::parse_networks;
use crate::locale::Locale;

pub const DEFAULT_FAIL_PREFIXES: &[&str] = &[
    "cdp_",
    "stealth_descriptors",
    "attach_shadow_patched",
    "document_intercepted",
    "html_automation_attr",
    "agent:",
    "bh_untrusted_activation",
    "behavior:no_interaction",
    "behavior:automated",
    "bh_hidden_activation",
    "bh_replayed",
    "bh_malformed",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttestMode {
    Off,
    Log,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeDeleteAction {
    Review,
    Kick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeDeleteMethod {
    Verify,
    Copy,
    Reaction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModerationMode {
    Off,
    Shadow,
    Confirmed,
    Enforce,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmMode {
    Off,
    Shadow,
    Assist,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmProvider {
    OpenAi,
    Gemini,
}

impl LlmProvider {
    /// The provider name used in verdicts, logs and the judge tables.
    pub const fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Gemini => "gemini",
        }
    }

    /// Provider defaults `(delete, review)`. Gemini's delete cut uses the three-question evaluation.
    pub const fn default_cuts(self) -> (f32, f32) {
        match self {
            Self::OpenAi => (0.72, 0.60),
            Self::Gemini => (0.794_214_2, 0.60),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmCombine {
    Single,
    And,
    Or,
    Mean,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinRulesMode {
    Auto,
    Shadow,
    Off,
}

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("missing required environment variable {0}")]
    Missing(&'static str),
    #[error("invalid environment variable {name}: expected {expected}")]
    Invalid { name: &'static str, expected: &'static str },
    #[error("environment variable {0} is not valid Unicode")]
    NonUnicode(&'static str),
}

#[derive(Clone)]
pub struct Settings {
    pub bot_token: String,
    pub public_base_url: String,
    pub cap_admin_key: String,
    pub cap_internal_url: String,
    pub cap_site_key_name: String,
    pub cap_hashwx_difficulty: i64,
    pub cap_block_agents: String,
    pub cap_behavior: String,
    pub cap_detect_automated_interactions: bool,
    pub db_path: String,
    pub web_host: String,
    pub web_port: i64,
    /// An empty set serves every group where the bot is an admin.
    pub allowed_chat_ids: BTreeSet<i64>,
    pub verify_timeout: i64,
    pub review_timeout: i64,
    pub initdata_max_age: i64,
    pub max_cap_attempts: i64,
    pub max_challenges_per_session: i64,
    pub ip_max_users_per_hour: i64,
    pub risk_fail_defaults: bool,
    pub risk_fail_prefixes: Vec<String>,
    pub risk_review_prefixes: Vec<String>,
    pub trust_cloudflare: bool,
    pub require_cloudflare: bool,
    pub trusted_proxy_cidrs: Vec<IpNet>,
    pub delete_service_messages: bool,
    pub legacy_initiator_allowed: bool,
    pub kick_min_days: i64,
    pub kick_target_max_days: i64,
    pub log_level: String,
    pub max_redeems_per_session: i64,
    pub review_cards_per_chat_per_10min: i64,
    pub rate_limit_max_keys: i64,
    pub attest_mode: AttestMode,
    pub account_scan: bool,
    bio_denylist: BTreeSet<String>,
    pub raid_joins_per_minute: usize,
    pub raid_joins_per_5_minutes: usize,
    pub raid_min_resolved_outcomes: usize,
    pub raid_max_pass_percent: u8,
    pub raid_rate_limit_min_joins_per_minute: usize,
    pub raid_min_seconds: i64,
    pub raid_end_below_joins_per_5_minutes: usize,
    pub probation_seconds: i64,
    pub probation_allow_photos: bool,
    pub moderation_mode: ModerationMode,
    pub moderation_mode_overrides: BTreeMap<i64, ModerationMode>,
    pub group_language: Locale,
    pub group_language_overrides: BTreeMap<i64, Locale>,
    pub shared_confirmation_groups: Vec<Vec<i64>>,
    pub probe_delete_chats: BTreeSet<i64>,
    pub probe_delete_action: ProbeDeleteAction,
    pub probe_delete_method: ProbeDeleteMethod,
    pub admin_chat_id: Option<i64>,
    profile_attribution_test_chat_id: Option<i64>,
    pub llm_mode: LlmMode,
    pub llm_provider: LlmProvider,
    pub llm_bio_chats: BTreeSet<i64>,
    pub llm_media_chats: BTreeSet<i64>,
    pub llm_ban_chats: BTreeSet<i64>,
    pub llm_combine: LlmCombine,
    /// Asked only when the primary times out, fails in transport, or answers 5xx or 429.
    pub llm_fallback_provider: Option<LlmProvider>,
    /// Delete cut for the primary provider's verdicts.
    pub llm_delete_threshold: f32,
    /// Review cut for the primary provider's verdicts; below it the verdict counts as clean.
    pub llm_review_threshold: f32,
    pub openai_api_key: Option<String>,
    pub gemini_api_key: Option<String>,
    pub llm_daily_calls: i64,
    pub llm_timeout_ms: i64,
    pub learner_on: bool,
    pub join_rules: JoinRulesMode,
    pub join_rule_raid_ban_ceiling: i64,
    pub learner_interval_hours: i64,
    pub learner_shadow_hours: i64,
    pub learner_min_senders: usize,
    pub learner_lookback_days: i64,
    pub learner_daily_calls: i64,
    pub learner_cards_per_hour: i64,
    pub learner_profile_lookups_per_hour: u64,
    pub learner_trusted_sample_per_day: usize,
    pub learner_new_account_id_cutoff: i64,
    pub learner_profile_signals: bool,
    #[cfg(test)]
    pub(crate) test_disable_feature_capture: bool,
    pub learner_timeout_ms: i64,
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("bot_token", &"[redacted]")
            .field("cap_admin_key", &"[redacted]")
            .field("openai_api_key", &self.openai_api_key.as_ref().map(|_| "[redacted]"))
            .field("gemini_api_key", &self.gemini_api_key.as_ref().map(|_| "[redacted]"))
            .field("web_port", &self.web_port)
            .field("attest_mode", &self.attest_mode)
            .field("raid_joins_per_minute", &self.raid_joins_per_minute)
            .field("raid_joins_per_5_minutes", &self.raid_joins_per_5_minutes)
            .field("raid_min_resolved_outcomes", &self.raid_min_resolved_outcomes)
            .field("raid_max_pass_percent", &self.raid_max_pass_percent)
            .field(
                "raid_rate_limit_min_joins_per_minute",
                &self.raid_rate_limit_min_joins_per_minute,
            )
            .field("raid_min_seconds", &self.raid_min_seconds)
            .field(
                "raid_end_below_joins_per_5_minutes",
                &self.raid_end_below_joins_per_5_minutes,
            )
            .field("moderation_mode", &self.moderation_mode)
            .field("moderation_mode_overrides", &self.moderation_mode_overrides)
            .field("group_language", &self.group_language)
            .field("group_language_overrides", &self.group_language_overrides)
            .field("llm_mode", &self.llm_mode)
            .field("llm_provider", &self.llm_provider)
            .field("llm_fallback_provider", &self.llm_fallback_provider)
            .field("join_rules", &self.join_rules)
            .field("join_rule_raid_ban_ceiling", &self.join_rule_raid_ban_ceiling)
            .finish_non_exhaustive()
    }
}

impl Settings {
    /// Build isolated settings for tests without changing the process environment.
    #[cfg(any(test, feature = "lab"))]
    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Result<Self, SettingsError> {
        let values: std::collections::BTreeMap<_, _> = pairs.into_iter().collect();
        Self::from_lookup(|name| Ok(values.get(name).map(|value| (*value).to_owned())))
    }

    pub fn from_env() -> Result<Self, SettingsError> {
        Self::from_lookup(|name| match env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => Err(SettingsError::NonUnicode(name)),
        })
    }

    pub fn public_origin(&self) -> &str {
        self.public_base_url.trim_end_matches('/')
    }

    pub fn chat_allowed(&self, chat_id: i64) -> bool {
        self.allowed_chat_ids.is_empty() || self.allowed_chat_ids.contains(&chat_id)
    }

    pub(crate) fn is_profile_attribution_test_chat(&self, chat_id: i64) -> bool {
        self.profile_attribution_test_chat_id == Some(chat_id)
    }

    pub fn probe_delete_enabled_for(&self, chat_id: i64) -> bool {
        self.probe_delete_chats.contains(&chat_id)
            && self.chat_allowed(chat_id)
            && self.admin_chat_id.is_some_and(|admin| admin != chat_id)
            && matches!(
                self.moderation_mode_for(chat_id),
                ModerationMode::Confirmed | ModerationMode::Enforce
            )
    }

    pub(crate) fn active_bio_denylist_chats(&self) -> usize {
        self.allowed_chat_ids
            .iter()
            .filter(|&&chat| self.bio_denylist_enabled_for(chat))
            .count()
    }

    pub fn bio_denylist_enabled_for(&self, chat_id: i64) -> bool {
        self.account_scan
            && !self.bio_denylist.is_empty()
            && chat_id < 0
            && self.allowed_chat_ids.contains(&chat_id)
            && self.admin_chat_id.is_some_and(|admin| admin != 0 && admin != chat_id)
            && matches!(
                self.moderation_mode_for(chat_id),
                ModerationMode::Confirmed | ModerationMode::Enforce
            )
    }

    pub fn denied_bio_destination(&self, chat_id: i64, destination: &str) -> bool {
        if !self.bio_denylist_enabled_for(chat_id) {
            return false;
        }
        let valid = if let Some(invite) = destination.strip_prefix("t.me/+") {
            !invite.is_empty()
                && invite
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        } else {
            (4..=32).contains(&destination.len())
                && destination.starts_with(|c: char| c.is_ascii_lowercase())
                && destination
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        };
        valid
            && self
                .bio_denylist
                .contains(&crate::gate::verifier::digest(&format!("gate-bio-v1:{destination}")))
    }

    fn gemini_enabled_for(&self, chat_id: i64, chats: &BTreeSet<i64>) -> bool {
        chats.contains(&chat_id)
            && self.chat_allowed(chat_id)
            && self.moderation_mode_for(chat_id) != ModerationMode::Off
            && self.llm_provider == LlmProvider::Gemini
            && self.llm_mode != LlmMode::Off
            && self.admin_chat_id.is_some_and(|admin| admin != 0 && admin != chat_id)
    }

    pub fn llm_bio_enabled_for(&self, chat_id: i64) -> bool {
        self.account_scan && self.gemini_enabled_for(chat_id, &self.llm_bio_chats)
    }

    pub fn llm_media_enabled_for(&self, chat_id: i64) -> bool {
        self.gemini_enabled_for(chat_id, &self.llm_media_chats)
    }

    pub fn llm_ban_enabled_for(&self, chat_id: i64) -> bool {
        self.llm_mode == LlmMode::Assist
            && self.moderation_mode_for(chat_id) == ModerationMode::Enforce
            && self.gemini_enabled_for(chat_id, &self.llm_ban_chats)
    }

    pub fn moderation_mode_for(&self, chat_id: i64) -> ModerationMode {
        self.moderation_mode_overrides
            .get(&chat_id)
            .copied()
            .unwrap_or(self.moderation_mode)
    }

    pub fn group_language_for(&self, chat_id: i64) -> Locale {
        self.group_language_overrides
            .get(&chat_id)
            .copied()
            .unwrap_or(self.group_language)
    }

    pub(crate) fn shared_confirmation_peers(&self, chat_id: i64) -> Vec<i64> {
        self.shared_confirmation_groups
            .iter()
            .find(|group| group.contains(&chat_id))
            .map_or_else(Vec::new, |group| {
                group.iter().copied().filter(|&id| id != chat_id).collect()
            })
    }

    pub(crate) fn learner_credentials(&self) -> Option<(i64, &str)> {
        self.learner_on
            .then_some(())
            .and(self.admin_chat_id.filter(|&id| id != 0))
            .zip(self.openai_api_key.as_deref())
            .filter(|(_, key)| crate::judge::provider::AuthHeader::new("authorization", key).is_some())
    }

    pub(crate) fn join_rule_learning(&self) -> bool {
        self.learner_on && self.join_rules != JoinRulesMode::Off
    }

    pub(crate) fn join_rule_enforcement_destination(&self, chat: i64) -> Option<i64> {
        self.admin_chat_id.filter(|&admin| {
            admin != 0
                && admin != chat
                && self.chat_allowed(chat)
                && self.learner_on
                && self.join_rules == JoinRulesMode::Auto
                && matches!(
                    self.moderation_mode_for(chat),
                    ModerationMode::Enforce | ModerationMode::Confirmed
                )
        })
    }

    fn from_lookup(
        lookup: impl Fn(&'static str) -> Result<Option<String>, SettingsError>,
    ) -> Result<Self, SettingsError> {
        let optional = |name| lookup(name).map(|value| value.filter(|value| !value.is_empty()));
        let required = |name| optional(name)?.ok_or(SettingsError::Missing(name));
        let string = |name, default: &str| -> Result<_, SettingsError> {
            Ok(lookup(name)?.unwrap_or_else(|| default.to_owned()))
        };
        let boolean = |name, default| {
            optional(name).map(|value| match value {
                None => default,
                Some(value) => matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
            })
        };
        let strict_boolean = |name, default| {
            let Some(value) = lookup(name)? else {
                return Ok(default);
            };
            match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Ok(true),
                "0" | "false" | "no" | "off" => Ok(false),
                _ => Err(SettingsError::Invalid {
                    name,
                    expected: "true or false",
                }),
            }
        };
        let number = |name, default| {
            optional(name)?
                .map(|value| integer(name, &value))
                .transpose()
                .map(|value| value.unwrap_or(default))
        };
        let positive = |name, default, max| {
            let value = number(name, default)?;
            if (1..=max).contains(&value) {
                Ok(value)
            } else {
                Err(SettingsError::Invalid {
                    name,
                    expected: if max == 30 {
                        "an integer from 1 to 30"
                    } else {
                        "a positive integer"
                    },
                })
            }
        };
        let raid_positive = |name, default| {
            let value = number(name, default)?;
            (value > 0).then_some(value).ok_or(SettingsError::Invalid {
                name,
                expected: "a positive integer",
            })
        };
        let strict_positive = |name, default| {
            let value = match lookup(name)? {
                Some(value) => integer(name, &value)?,
                None => default,
            };
            (value > 0).then_some(value).ok_or(SettingsError::Invalid {
                name,
                expected: "a positive integer",
            })
        };
        let raid_count = |name, default| {
            usize::try_from(raid_positive(name, default)?).map_err(|_| SettingsError::Invalid {
                name,
                expected: "a positive count",
            })
        };
        let raid_max_pass_percent = match optional("RAID_MAX_PASS_PERCENT")? {
            Some(value) => parse_decimal_i64(&value)
                .and_then(|value| u8::try_from(value).ok())
                .filter(|&value| value <= 100)
                .ok_or(SettingsError::Invalid {
                    name: "RAID_MAX_PASS_PERCENT",
                    expected: "an integer from 0 to 100",
                })?,
            None => 20,
        };

        let bot_token = required("BOT_TOKEN")?;
        let public_base_url = required("PUBLIC_BASE_URL")?;
        let cap_admin_key = required("CAP_ADMIN_KEY")?;
        let allowed_chat_ids = lookup("ALLOWED_CHAT_IDS")?
            .unwrap_or_default()
            .replace(' ', "")
            .split(',')
            .filter(|part| !part.is_empty())
            .map(|part| integer("ALLOWED_CHAT_IDS", part))
            .collect::<Result<_, _>>()?;
        let llm_chats = |name| -> Result<BTreeSet<i64>, SettingsError> {
            let raw = lookup(name)?.unwrap_or_default();
            if raw.trim().is_empty() {
                return Ok(BTreeSet::new());
            }
            raw.split(',')
                .map(|part| {
                    parse_decimal_i64(part)
                        .filter(|&id| id < 0)
                        .ok_or(SettingsError::Invalid {
                            name,
                            expected: "comma-separated negative chat IDs",
                        })
                })
                .collect()
        };
        let admin_chat_id = optional("ADMIN_CHAT_ID")?
            .map(|value| integer("ADMIN_CHAT_ID", &value))
            .transpose()?;
        let shared_confirmation_groups = parse_shared_confirmation_groups(
            &lookup("SHARED_CONFIRMATION_GROUPS")?.unwrap_or_default(),
            &allowed_chat_ids,
            admin_chat_id,
        )?;
        let risk_fail_defaults = strict_boolean("RISK_FAIL_DEFAULTS", true)?;
        let mut risk_fail_prefixes = Vec::new();
        if risk_fail_defaults {
            risk_fail_prefixes.extend(DEFAULT_FAIL_PREFIXES.iter().map(|prefix| (*prefix).to_owned()));
        }
        risk_fail_prefixes.extend(csv(&lookup("RISK_FAIL_PREFIXES")?.unwrap_or_default()).map(str::to_owned));
        let risk_review_prefixes = csv(&lookup("RISK_REVIEW_PREFIXES")?.unwrap_or_default())
            .map(str::to_owned)
            .collect();
        let cidrs = lookup("TRUSTED_PROXY_CIDRS")?.unwrap_or_default();
        let cidrs: Vec<_> = csv(&cidrs).collect();
        let trusted_proxy_cidrs = parse_networks(&cidrs).map_err(|_| SettingsError::Invalid {
            name: "TRUSTED_PROXY_CIDRS",
            expected: "a comma-separated list of IP networks",
        })?;

        let probation_seconds = number("PROBATION_SECONDS", 86_400)?;
        let rate_limit_max_keys = number("RATE_LIMIT_MAX_KEYS", 200_000)?;
        if rate_limit_max_keys <= 0 {
            return Err(SettingsError::Invalid {
                name: "RATE_LIMIT_MAX_KEYS",
                expected: "a positive capacity",
            });
        }
        // Telegram interprets dates outside its finite restriction window as permanent.
        if probation_seconds != 0 && !(30..=366 * 86_400).contains(&probation_seconds) {
            return Err(SettingsError::Invalid {
                name: "PROBATION_SECONDS",
                expected: "0 or a finite Telegram restriction from 30 seconds to 366 days",
            });
        }

        let providers = [("openai", LlmProvider::OpenAi), ("gemini", LlmProvider::Gemini)];
        let primary = optional("LLM_PROVIDER")?;
        // Only install the default pair when neither provider was specified. An empty fallback disables it.
        let llm_fallback_provider = match lookup("LLM_FALLBACK_PROVIDER")?.as_deref() {
            None if primary.is_none() => Some(LlmProvider::OpenAi),
            None | Some("") => None,
            Some(value) => Some(parse_mode(
                "LLM_FALLBACK_PROVIDER",
                value,
                &providers,
                "openai or gemini",
            )?),
        };
        // Older configurations could select Gemini as fallback with an implicit OpenAI primary.
        let default_primary = match llm_fallback_provider {
            Some(LlmProvider::Gemini) => LlmProvider::OpenAi,
            _ => LlmProvider::Gemini,
        };
        let llm_provider = mode("LLM_PROVIDER", primary, default_primary, &providers, "openai or gemini")?;
        if llm_fallback_provider == Some(llm_provider) {
            return Err(SettingsError::Invalid {
                name: "LLM_FALLBACK_PROVIDER",
                expected: "a provider other than LLM_PROVIDER",
            });
        }
        let (default_delete, default_review) = llm_provider.default_cuts();
        let llm_delete_threshold = optional("LLM_DELETE_THRESHOLD")?
            .map(|value| probability("LLM_DELETE_THRESHOLD", &value))
            .transpose()?
            .unwrap_or(default_delete);
        let llm_review_threshold = optional("LLM_REVIEW_THRESHOLD")?
            .map(|value| probability("LLM_REVIEW_THRESHOLD", &value))
            .transpose()?
            .unwrap_or(default_review);
        if llm_review_threshold > llm_delete_threshold {
            return Err(SettingsError::Invalid {
                name: "LLM_REVIEW_THRESHOLD",
                expected: "a value not above LLM_DELETE_THRESHOLD",
            });
        }

        const PROFILE_ATTRIBUTION_TEST_CHAT: &str = "PROFILE_ATTRIBUTION_TEST_CHAT_ID";
        let settings = Self {
            bot_token,
            public_base_url,
            cap_admin_key,
            cap_internal_url: string("CAP_INTERNAL_URL", "http://cap:3000")?,
            cap_site_key_name: string("CAP_SITE_KEY_NAME", "zeta-gate")?,
            cap_hashwx_difficulty: number("CAP_HASHWX_DIFFICULTY", 1_000_000)?,
            cap_block_agents: string("CAP_BLOCK_AGENTS", "identified")?,
            cap_behavior: string("CAP_BEHAVIOR", "report")?,
            cap_detect_automated_interactions: strict_boolean("CAP_DETECT_AUTOMATED_INTERACTIONS", true)?,
            db_path: string("DB_PATH", "/data/gate.db")?,
            web_host: string("WEB_HOST", "0.0.0.0")?,
            web_port: number("WEB_PORT", 8080)?,
            allowed_chat_ids,
            verify_timeout: number("VERIFY_TIMEOUT", 300)?,
            review_timeout: number("REVIEW_TIMEOUT", 1800)?,
            initdata_max_age: number("INITDATA_MAX_AGE", 600)?,
            max_cap_attempts: number("MAX_CAP_ATTEMPTS", 3)?,
            max_challenges_per_session: number("MAX_CHALLENGES_PER_SESSION", 12)?,
            ip_max_users_per_hour: number("IP_MAX_USERS_PER_HOUR", 4)?,
            risk_fail_defaults,
            risk_fail_prefixes,
            risk_review_prefixes,
            trust_cloudflare: boolean("TRUST_CLOUDFLARE", true)?,
            require_cloudflare: boolean("REQUIRE_CLOUDFLARE", false)?,
            trusted_proxy_cidrs,
            delete_service_messages: boolean("DELETE_SERVICE_MESSAGES", true)?,
            legacy_initiator_allowed: boolean("LEGACY_INITIATOR_ALLOWED", true)?,
            kick_min_days: number("KICK_MIN_DAYS", 30)?,
            kick_target_max_days: number("KICK_TARGET_MAX_DAYS", 30)?,
            log_level: string("LOG_LEVEL", "INFO")?,
            max_redeems_per_session: number("MAX_REDEEMS_PER_SESSION", 6)?,
            review_cards_per_chat_per_10min: number("REVIEW_CARDS_PER_CHAT_PER_10MIN", 5)?,
            rate_limit_max_keys,
            attest_mode: mode(
                "ATTEST_MODE",
                optional("ATTEST_MODE")?,
                AttestMode::Log,
                &[("off", AttestMode::Off), ("log", AttestMode::Log)],
                "off or log",
            )?,
            account_scan: strict_boolean("ACCOUNT_SCAN", true)?,
            bio_denylist: parse_bio_denylist(&lookup("GATE_BIO_DENYLIST")?.unwrap_or_default())?,
            raid_joins_per_minute: raid_count("RAID_JOINS_PER_MINUTE", 10)?,
            raid_joins_per_5_minutes: raid_count("RAID_JOINS_PER_5_MINUTES", 15)?,
            raid_min_resolved_outcomes: raid_count("RAID_MIN_RESOLVED_OUTCOMES", 10)?,
            raid_max_pass_percent,
            raid_rate_limit_min_joins_per_minute: raid_count("RAID_RATE_LIMIT_MIN_JOINS_PER_MINUTE", 5)?,
            raid_min_seconds: raid_positive("RAID_MIN_SECONDS", 600)?,
            raid_end_below_joins_per_5_minutes: raid_count("RAID_END_BELOW_JOINS_PER_5_MINUTES", 5)?,
            probation_seconds,
            probation_allow_photos: strict_boolean("PROBATION_ALLOW_PHOTOS", true)?,
            moderation_mode: optional("MODERATION_MODE")?
                .map(|value| parse_moderation_mode("MODERATION_MODE", &value))
                .transpose()?
                .unwrap_or(ModerationMode::Confirmed),
            moderation_mode_overrides: parse_moderation_mode_overrides(
                &lookup("MODERATION_MODE_OVERRIDES")?.unwrap_or_default(),
            )?,
            group_language: parse_group_language("GROUP_LANGUAGE", &lookup("GROUP_LANGUAGE")?.unwrap_or_default())?,
            group_language_overrides: parse_group_language_overrides(
                &lookup("GROUP_LANGUAGE_OVERRIDES")?.unwrap_or_default(),
            )?,
            shared_confirmation_groups,
            probe_delete_chats: lookup("PROBE_DELETE_CHAT_IDS")?
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| integer("PROBE_DELETE_CHAT_IDS", part))
                .collect::<Result<_, _>>()?,
            probe_delete_action: mode(
                "PROBE_DELETE_ACTION",
                optional("PROBE_DELETE_ACTION")?,
                ProbeDeleteAction::Review,
                &[("review", ProbeDeleteAction::Review), ("kick", ProbeDeleteAction::Kick)],
                "review or kick",
            )?,
            probe_delete_method: mode(
                "PROBE_DELETE_METHOD",
                optional("PROBE_DELETE_METHOD")?,
                ProbeDeleteMethod::Verify,
                &[
                    ("verify", ProbeDeleteMethod::Verify),
                    ("copy", ProbeDeleteMethod::Copy),
                    ("reaction", ProbeDeleteMethod::Reaction),
                ],
                "verify, copy or reaction",
            )?,
            admin_chat_id,
            profile_attribution_test_chat_id: optional(PROFILE_ATTRIBUTION_TEST_CHAT)?
                .map(|value| integer(PROFILE_ATTRIBUTION_TEST_CHAT, &value))
                .transpose()?,
            llm_mode: mode(
                "LLM_MODE",
                optional("LLM_MODE")?,
                LlmMode::Off,
                &[
                    ("off", LlmMode::Off),
                    ("shadow", LlmMode::Shadow),
                    ("assist", LlmMode::Assist),
                ],
                "off, shadow or assist",
            )?,
            llm_provider,
            llm_bio_chats: llm_chats("LLM_BIO_CHAT_IDS")?,
            llm_media_chats: llm_chats("LLM_MEDIA_CHAT_IDS")?,
            llm_ban_chats: llm_chats("LLM_BAN_CHAT_IDS")?,
            llm_combine: mode(
                "LLM_COMBINE",
                optional("LLM_COMBINE")?,
                LlmCombine::Single,
                &[
                    ("single", LlmCombine::Single),
                    ("and", LlmCombine::And),
                    ("or", LlmCombine::Or),
                    ("mean", LlmCombine::Mean),
                ],
                "one of single/and/or/mean",
            )?,
            llm_fallback_provider,
            llm_delete_threshold,
            llm_review_threshold,
            openai_api_key: optional("OPENAI_API_KEY")?,
            gemini_api_key: optional("GEMINI_API_KEY")?,
            llm_daily_calls: number("LLM_DAILY_CALLS", 300)?,
            llm_timeout_ms: number("LLM_TIMEOUT_MS", 1500)?,
            learner_on: mode(
                "LEARNER_MODE",
                optional("LEARNER_MODE")?,
                false,
                &[("off", false), ("on", true)],
                "off or on",
            )?,
            join_rule_raid_ban_ceiling: strict_positive("JOIN_RULE_RAID_BAN_CEILING", 50)?,
            join_rules: mode(
                "JOIN_RULES",
                lookup("JOIN_RULES")?,
                JoinRulesMode::Auto,
                &[
                    ("auto", JoinRulesMode::Auto),
                    ("shadow", JoinRulesMode::Shadow),
                    ("off", JoinRulesMode::Off),
                ],
                "auto, shadow or off",
            )?,
            learner_interval_hours: positive("LEARNER_INTERVAL_HOURS", 6, i64::MAX / 3600)?,
            learner_shadow_hours: positive("LEARNER_SHADOW_HOURS", 72, i64::MAX / 3600)?,
            learner_min_senders: positive("LEARNER_MIN_SENDERS", 3, isize::MAX as i64)? as usize,
            learner_lookback_days: positive("LEARNER_LOOKBACK_DAYS", 14, 30)?,
            learner_daily_calls: number("LEARNER_DAILY_CALLS", 8)?,
            learner_cards_per_hour: number("LEARNER_CARDS_PER_HOUR", 10)?,
            learner_profile_lookups_per_hour: number("LEARNER_PROFILE_LOOKUPS_PER_HOUR", 180)?.max(0) as u64,
            learner_trusted_sample_per_day: number("LEARNER_TRUSTED_SAMPLE_PER_DAY", 120)?.max(0) as usize,
            learner_new_account_id_cutoff: strict_positive(
                "LEARNER_NEW_ACCOUNT_ID_CUTOFF",
                crate::feature_rules::DEFAULT_NEW_ACCOUNT_ID_CUTOFF,
            )?,
            learner_profile_signals: mode(
                "LEARNER_PROFILE_SIGNALS",
                optional("LEARNER_PROFILE_SIGNALS")?,
                true,
                &[("off", false), ("on", true)],
                "off or on",
            )?,
            #[cfg(test)]
            test_disable_feature_capture: false,
            learner_timeout_ms: number("LEARNER_TIMEOUT_MS", 120_000)?.clamp(1, 300_000),
        };

        let Some(chat_id) = settings.profile_attribution_test_chat_id else {
            return Ok(settings);
        };
        let expected = if chat_id >= 0 {
            "one negative group ID"
        } else if !settings.allowed_chat_ids.contains(&chat_id) {
            "a group listed explicitly in ALLOWED_CHAT_IDS"
        } else if !settings
            .admin_chat_id
            .is_some_and(|admin| admin != 0 && admin != chat_id)
        {
            "a group distinct from a configured nonzero ADMIN_CHAT_ID"
        } else if settings
            .shared_confirmation_groups
            .iter()
            .any(|group| group.contains(&chat_id))
        {
            "a group outside SHARED_CONFIRMATION_GROUPS"
        } else if settings.moderation_mode_for(chat_id) != ModerationMode::Shadow {
            "a group whose effective moderation mode is shadow"
        } else if settings.probe_delete_action != ProbeDeleteAction::Review {
            "PROBE_DELETE_ACTION=review"
        } else if settings.probe_delete_chats.contains(&chat_id) {
            "a group outside PROBE_DELETE_CHAT_IDS"
        } else {
            return Ok(settings);
        };
        Err(SettingsError::Invalid {
            name: PROFILE_ATTRIBUTION_TEST_CHAT,
            expected,
        })
    }
}

fn csv(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',').map(str::trim).filter(|part| !part.is_empty())
}

fn probability(name: &'static str, value: &str) -> Result<f32, SettingsError> {
    value
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|parsed| (0.0..=1.0).contains(parsed))
        .ok_or(SettingsError::Invalid {
            name,
            expected: "a probability from 0 to 1",
        })
}

fn integer(name: &'static str, value: &str) -> Result<i64, SettingsError> {
    parse_decimal_i64(value).ok_or(SettingsError::Invalid {
        name,
        expected: "a signed 64-bit decimal integer",
    })
}

/// Parse Python-style decimal input in the range used by Telegram and SQLite.
pub(crate) fn parse_decimal_i64(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Ok(parsed) = value.parse() {
        return Some(parsed);
    }

    // Python's int() also accepts separators between decimal digits and Unicode Nd characters.
    let (sign, digits) = match value.as_bytes().first() {
        Some(b'+' | b'-') => value.split_at(1),
        _ => ("", value),
    };
    let mut ascii = sign.to_owned();
    for part in digits.split('_') {
        if part.is_empty() {
            return None;
        }
        for digit in part.chars() {
            ascii.push(decimal_digit(digit)?);
        }
    }
    ascii.parse().ok()
}

fn decimal_digit(ch: char) -> Option<char> {
    if ch.is_ascii_digit() {
        return Some(ch);
    }
    if ch.general_category() != GeneralCategory::DecimalNumber {
        return None;
    }
    // Unicode decimal digits come in contiguous sets of ten starting at zero.
    let code = u32::from(ch);
    let preceded_by = (0..code)
        .rev()
        .map_while(char::from_u32)
        .take_while(|prev| prev.general_category() == GeneralCategory::DecimalNumber)
        .count();
    char::from_digit((preceded_by % 10) as u32, 10)
}

fn mode<T: Copy>(
    name: &'static str,
    input: Option<String>,
    default: T,
    choices: &[(&str, T)],
    expected: &'static str,
) -> Result<T, SettingsError> {
    let Some(input) = input else { return Ok(default) };
    parse_mode(name, &input, choices, expected)
}

fn parse_mode<T: Copy>(
    name: &'static str,
    input: &str,
    choices: &[(&str, T)],
    expected: &'static str,
) -> Result<T, SettingsError> {
    let input = input.trim();
    choices
        .iter()
        .find_map(|(label, mode)| (*label == input).then_some(*mode))
        .ok_or(SettingsError::Invalid { name, expected })
}

fn parse_moderation_mode(name: &'static str, value: &str) -> Result<ModerationMode, SettingsError> {
    parse_mode(
        name,
        value,
        &[
            ("off", ModerationMode::Off),
            ("shadow", ModerationMode::Shadow),
            ("confirmed", ModerationMode::Confirmed),
            ("enforce", ModerationMode::Enforce),
        ],
        "off, shadow, confirmed or enforce",
    )
}

fn parse_moderation_mode_overrides(raw: &str) -> Result<BTreeMap<i64, ModerationMode>, SettingsError> {
    const NAME: &str = "MODERATION_MODE_OVERRIDES";
    let mut overrides = BTreeMap::new();
    if raw.trim().is_empty() {
        return Ok(overrides);
    }
    for pair in raw.split(',') {
        let (chat_id, value) = pair.split_once(':').ok_or(SettingsError::Invalid {
            name: NAME,
            expected: "comma-separated chat_id:mode pairs",
        })?;
        let chat_id = integer(NAME, chat_id)?;
        let mode = parse_moderation_mode(NAME, value)?;
        if overrides.insert(chat_id, mode).is_some() {
            return Err(SettingsError::Invalid {
                name: NAME,
                expected: "unique chat IDs",
            });
        }
    }
    Ok(overrides)
}

fn parse_locale(name: &'static str, value: &str) -> Result<Locale, SettingsError> {
    Locale::parse_config(value).map_err(|_| SettingsError::Invalid {
        name,
        expected: Locale::ACCEPTED_TAGS,
    })
}

fn parse_group_language(name: &'static str, raw: &str) -> Result<Locale, SettingsError> {
    if raw.trim().is_empty() {
        return Ok(Locale::default());
    }
    parse_locale(name, raw)
}

fn parse_group_language_overrides(raw: &str) -> Result<BTreeMap<i64, Locale>, SettingsError> {
    const NAME: &str = "GROUP_LANGUAGE_OVERRIDES";
    let mut overrides = BTreeMap::new();
    if raw.trim().is_empty() {
        return Ok(overrides);
    }
    for pair in raw.split(',') {
        let (chat_id, value) = pair.split_once(':').ok_or(SettingsError::Invalid {
            name: NAME,
            expected: "comma-separated chat_id:tag pairs",
        })?;
        let chat_id = integer(NAME, chat_id)?;
        let locale = parse_locale(NAME, value)?;
        if overrides.insert(chat_id, locale).is_some() {
            return Err(SettingsError::Invalid {
                name: NAME,
                expected: "unique chat IDs",
            });
        }
    }
    Ok(overrides)
}

fn parse_bio_denylist(raw: &str) -> Result<BTreeSet<String>, SettingsError> {
    let mut entries = BTreeSet::new();
    if raw.trim().is_empty() {
        return Ok(entries);
    }
    for hash in raw.split(',').map(str::trim) {
        if hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(SettingsError::Invalid {
                name: "GATE_BIO_DENYLIST",
                expected: "comma-separated SHA-256 hex digests",
            });
        }
        entries.insert(hash.to_ascii_lowercase());
    }
    Ok(entries)
}

fn parse_shared_confirmation_groups(
    raw: &str,
    allowed: &BTreeSet<i64>,
    admin: Option<i64>,
) -> Result<Vec<Vec<i64>>, SettingsError> {
    const NAME: &str = "SHARED_CONFIRMATION_GROUPS";
    let invalid = || SettingsError::Invalid {
        name: NAME,
        expected: "semicolon-separated pools of at least two distinct nonzero IDs from ALLOWED_CHAT_IDS, excluding ADMIN_CHAT_ID",
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = BTreeSet::new();
    raw.split(';')
        .map(|group| {
            let ids = group
                .split(',')
                .map(|token| {
                    let id = integer(NAME, token)?;
                    if id == 0 || Some(id) == admin || !allowed.contains(&id) || !seen.insert(id) {
                        return Err(invalid());
                    }
                    Ok(id)
                })
                .collect::<Result<Vec<_>, _>>()?;
            if ids.len() < 2 {
                return Err(invalid());
            }
            Ok(ids)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(overrides: &[(&str, &str)]) -> Result<Settings, SettingsError> {
        Settings::from_lookup(|key| {
            Ok(overrides
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| *value)
                .or(match key {
                    "BOT_TOKEN" => Some("test-bot-token"),
                    "CAP_ADMIN_KEY" => Some("test-cap-key"),
                    "PUBLIC_BASE_URL" => Some("https://example.test///"),
                    _ => None,
                })
                .map(str::to_owned))
        })
    }

    #[test]
    fn new_switches_require_explicit_recognized_boolean_values() {
        type ReadFlag = fn(&Settings) -> bool;
        let switches: [(&str, ReadFlag); 4] = [
            ("RISK_FAIL_DEFAULTS", |settings| settings.risk_fail_defaults),
            ("CAP_DETECT_AUTOMATED_INTERACTIONS", |settings| {
                settings.cap_detect_automated_interactions
            }),
            ("ACCOUNT_SCAN", |settings| settings.account_scan),
            ("PROBATION_ALLOW_PHOTOS", |settings| settings.probation_allow_photos),
        ];
        for (key, read) in switches {
            assert!(read(&load(&[]).unwrap()));
            for truthy in ["1", "tRuE", "YeS", " on "] {
                assert!(read(&load(&[(key, truthy)]).unwrap()));
            }
            for falsey in ["0", " FaLsE ", "NO", "oFf"] {
                assert!(!read(&load(&[(key, falsey)]).unwrap()));
            }
            for invalid in ["y", "n", "ture", "", "   "] {
                assert!(
                    matches!(
                        load(&[(key, invalid)]),
                        Err(SettingsError::Invalid { name, .. }) if name == key
                    ),
                    "{key} unexpectedly accepted {invalid:?}"
                );
            }
        }
    }

    #[test]
    fn rate_limit_map_requires_positive_capacity_at_startup() {
        for raw in ["0", "-1"] {
            assert!(matches!(
                load(&[("RATE_LIMIT_MAX_KEYS", raw)]),
                Err(SettingsError::Invalid {
                    name: "RATE_LIMIT_MAX_KEYS",
                    ..
                })
            ));
        }
        assert_eq!(load(&[("RATE_LIMIT_MAX_KEYS", "1")]).unwrap().rate_limit_max_keys, 1);
    }

    #[test]
    fn moderation_mode_overrides_are_optional_and_fall_back_to_the_global_mode() {
        use ModerationMode::{Confirmed, Enforce, Off, Shadow};

        let settings = load(&[
            ("MODERATION_MODE", "confirmed"),
            (
                "MODERATION_MODE_OVERRIDES",
                " -1001234567890:shadow ,\t-1009876543210 : enforce, 12:off, 34:confirmed ",
            ),
        ])
        .unwrap();
        assert_eq!(settings.moderation_mode_overrides.len(), 4);
        assert_eq!(settings.moderation_mode_for(-1001234567890), Shadow);
        assert_eq!(settings.moderation_mode_for(-1009876543210), Enforce);
        assert_eq!(settings.moderation_mode_for(12), Off);
        assert_eq!(settings.moderation_mode_for(34), Confirmed);
        assert_eq!(settings.moderation_mode_for(56), Confirmed);
        assert!(format!("{settings:?}").contains("moderation_mode_overrides"));

        for extra in [None, Some(""), Some(" \t ")] {
            let mut pairs = vec![("MODERATION_MODE", "shadow")];
            pairs.extend(extra.map(|value| ("MODERATION_MODE_OVERRIDES", value)));
            let settings = load(&pairs).unwrap();
            assert!(settings.moderation_mode_overrides.is_empty());
            assert_eq!(settings.moderation_mode_for(-100), Shadow);
        }
    }

    #[test]
    fn rejects_invalid_moderation_mode_overrides() {
        for raw in [
            "-100:shadow,-0100:enforce",
            "-100:invalid",
            "-100:SHADOW",
            "chat:shadow",
            "9223372036854775808:shadow",
            ":shadow",
            "-100:",
            "-100",
            "-100:shadow:off",
            "-100:shadow,",
            "-100:shadow, ,12:off",
        ] {
            assert!(
                matches!(
                    load(&[("MODERATION_MODE_OVERRIDES", raw)]),
                    Err(SettingsError::Invalid {
                        name: "MODERATION_MODE_OVERRIDES",
                        ..
                    })
                ),
                "accepted {raw:?}"
            );
        }
    }

    #[test]
    fn group_language_defaults_and_accepts_canonical_tags_case_insensitively() {
        for raw in [None, Some(""), Some(" \t ")] {
            let pairs: Vec<_> = raw.into_iter().map(|value| ("GROUP_LANGUAGE", value)).collect();
            let settings = load(&pairs).unwrap();
            assert_eq!(settings.group_language, Locale::ZhTw);
            assert!(settings.group_language_overrides.is_empty());
            assert_eq!(settings.group_language_for(-1001234567890), Locale::ZhTw);
        }

        for (raw, expected) in [
            ("zh-TW", Locale::ZhTw),
            ("zh-tw", Locale::ZhTw),
            (" ZH-TW \t", Locale::ZhTw),
            ("zh-CN", Locale::ZhCn),
            (" zh-cn ", Locale::ZhCn),
            ("en", Locale::En),
            (" EN ", Locale::En),
            ("ja", Locale::Ja),
            ("\tJa ", Locale::Ja),
            ("ru", Locale::Ru),
            (" RU ", Locale::Ru),
        ] {
            let settings = load(&[("GROUP_LANGUAGE", raw)]).unwrap();
            assert_eq!(settings.group_language, expected, "{raw:?}");
            assert_eq!(settings.group_language_for(-1001234567890), expected, "{raw:?}");
        }
    }

    #[test]
    fn rejects_invalid_group_language_with_var_name_and_accepted_tags() {
        for raw in ["fr", "zh", "zh-Hans", "zh_TW", "en-US", "ja-JP", "ru-RU", "en,ja"] {
            let err = load(&[("GROUP_LANGUAGE", raw)]).expect_err(&format!("accepted {raw:?}"));
            assert!(
                matches!(
                    err,
                    SettingsError::Invalid {
                        name: "GROUP_LANGUAGE",
                        expected,
                    } if expected == Locale::ACCEPTED_TAGS
                ),
                "unexpected error for {raw:?}: {err:?}"
            );
            let message = err.to_string();
            assert!(message.contains("GROUP_LANGUAGE"), "{message:?}");
            assert!(message.contains(Locale::ACCEPTED_TAGS), "{message:?}");
        }
    }

    #[test]
    fn group_language_overrides_are_optional_and_fall_back_to_group_language() {
        use Locale::{En, Ja, Ru, ZhCn, ZhTw};

        let settings = load(&[
            ("GROUP_LANGUAGE", " en "),
            (
                "GROUP_LANGUAGE_OVERRIDES",
                " -1001234567890:zh-CN ,\t-1009876543210 : JA, 12:en, 34:RU, 56:zh-tw ",
            ),
        ])
        .unwrap();
        assert_eq!(settings.group_language, En);
        assert_eq!(settings.group_language_overrides.len(), 5);
        assert_eq!(settings.group_language_for(-1001234567890), ZhCn);
        assert_eq!(settings.group_language_for(-1009876543210), Ja);
        assert_eq!(settings.group_language_for(12), En);
        assert_eq!(settings.group_language_for(34), Ru);
        assert_eq!(settings.group_language_for(56), ZhTw);
        assert_eq!(settings.group_language_for(78), En);

        let debug = format!("{settings:?}");
        assert!(debug.contains("group_language"));
        assert!(debug.contains("group_language_overrides"));

        for extra in [None, Some(""), Some(" \t ")] {
            let mut pairs = vec![("GROUP_LANGUAGE", "ja")];
            pairs.extend(extra.map(|value| ("GROUP_LANGUAGE_OVERRIDES", value)));
            let settings = load(&pairs).unwrap();
            assert!(settings.group_language_overrides.is_empty());
            assert_eq!(settings.group_language_for(-1001234567890), Ja);
        }
    }

    #[test]
    fn rejects_invalid_group_language_overrides() {
        for raw in [
            "-1001234567890:zh-CN,-1001234567890:ja",
            "-100:zh-CN,-0100:ja",
            "chat:en",
            "9223372036854775808:en",
            ":en",
            "-100",
            "-100:en,",
            "-100:en, ,12:ja",
        ] {
            assert!(
                matches!(
                    load(&[("GROUP_LANGUAGE_OVERRIDES", raw)]),
                    Err(SettingsError::Invalid {
                        name: "GROUP_LANGUAGE_OVERRIDES",
                        ..
                    })
                ),
                "accepted {raw:?}"
            );
        }

        for raw in [
            "-1001234567890:fr",
            "-1001234567890:zh",
            "-1001234567890:zh_CN",
            "-1001234567890:en-US",
            "-1001234567890:",
            "-1001234567890:   ",
            "-1001234567890:ja:en",
            "-1001234567890:zh-CN,-1009876543210:ko",
        ] {
            let err = load(&[("GROUP_LANGUAGE_OVERRIDES", raw)]).expect_err(&format!("accepted {raw:?}"));
            assert!(
                matches!(
                    err,
                    SettingsError::Invalid {
                        name: "GROUP_LANGUAGE_OVERRIDES",
                        expected,
                    } if expected == Locale::ACCEPTED_TAGS
                ),
                "unexpected error for {raw:?}: {err:?}"
            );
            let message = err.to_string();
            assert!(message.contains("GROUP_LANGUAGE_OVERRIDES"), "{message:?}");
            assert!(message.contains(Locale::ACCEPTED_TAGS), "{message:?}");
        }
    }

    #[test]
    fn shared_confirmation_groups_are_optional_and_disjoint() {
        let settings = load(&[
            ("ALLOWED_CHAT_IDS", "-100123,-100321,-100111,-100222"),
            ("SHARED_CONFIRMATION_GROUPS", " -100123, -100321 ; -100111, -100222 "),
        ])
        .unwrap();
        assert_eq!(
            settings.shared_confirmation_groups,
            [vec![-100123, -100321], vec![-100111, -100222]]
        );
        assert!(load(&[]).unwrap().shared_confirmation_groups.is_empty());
        assert!(
            load(&[("SHARED_CONFIRMATION_GROUPS", " \t ")])
                .unwrap()
                .shared_confirmation_groups
                .is_empty()
        );
    }

    #[test]
    fn rejects_invalid_shared_confirmation_groups() {
        for (pools, allowed) in [
            ("-100123,-100321;", "-100123,-100321"),
            ("-100123,-100321,", "-100123,-100321"),
            ("-100123,nope", "-100123,-100321"),
            ("-100123,0", "-100123,0"),
            ("-100123", "-100123,-100321"),
            ("-100123,-0100123", "-100123,-100321"),
            ("-100123,-100321;-100321,-100111", "-100123,-100321,-100111"),
            ("-100123,-100999", "-100123,-100999"),
            ("-100123,-100321", "-100123"),
            ("-100123,-100321", ""),
        ] {
            assert!(
                matches!(
                    load(&[
                        ("SHARED_CONFIRMATION_GROUPS", pools),
                        ("ALLOWED_CHAT_IDS", allowed),
                        ("ADMIN_CHAT_ID", "-100999")
                    ]),
                    Err(SettingsError::Invalid {
                        name: "SHARED_CONFIRMATION_GROUPS",
                        ..
                    })
                ),
                "{pools:?} with {allowed:?}"
            );
        }
    }

    #[test]
    fn bio_denylist_rejects_malformed_entries() {
        let hash = "a".repeat(64);
        for raw in [
            format!("-1001:{hash}"),
            format!("{hash},"),
            format!("{hash}, ,{hash}"),
            format!("{hash},{}", &hash[1..]),
            format!("{hash}0"),
            format!("{}z", &hash[1..]),
            "example_seller".to_owned(),
            "t.me/+AbC_12-Z".to_owned(),
        ] {
            assert!(matches!(
                load(&[("GATE_BIO_DENYLIST", &raw)]),
                Err(SettingsError::Invalid {
                    name: "GATE_BIO_DENYLIST",
                    ..
                })
            ));
        }
        for raw in ["", "  "] {
            assert!(load(&[("GATE_BIO_DENYLIST", raw)]).unwrap().bio_denylist.is_empty());
        }
    }

    #[test]
    fn bio_denylist_shares_exact_destinations_across_managed_groups() {
        let hash = |dest| crate::gate::verifier::digest(&format!("gate-bio-v1:{dest}"));
        let invalid = [
            "example.org",
            "t.me/+",
            "t.me/+abc/",
            "@example_seller",
            "Example_Seller",
            "1234",
            "abc",
        ];
        let mut entries = vec![hash("example_seller").to_uppercase(), hash("t.me/+AbC_12-Z")];
        entries.extend(invalid.map(hash));
        let settings = load(&[
            ("GATE_BIO_DENYLIST", &entries.join(", ")),
            ("ADMIN_CHAT_ID", "-2001"),
            ("ALLOWED_CHAT_IDS", "-1001,-1002,-1003,-2001,42,-1004"),
            ("SHARED_CONFIRMATION_GROUPS", "-1001,-1002"),
            ("MODERATION_MODE_OVERRIDES", "-1004:shadow"),
            ("LLM_PROVIDER", "openai"),
            ("LLM_MODE", "off"),
        ])
        .unwrap();
        assert!(settings.denied_bio_destination(-1001, "example_seller"));
        assert!(settings.denied_bio_destination(-1001, "t.me/+AbC_12-Z"));
        assert!(!settings.denied_bio_destination(-1001, "t.me/+abc_12-Z"));
        assert!(!settings.denied_bio_destination(-1001, "example_seller2"));
        assert_eq!(settings.active_bio_denylist_chats(), 3);
        assert!(settings.denied_bio_destination(-1002, "example_seller"));
        assert!(settings.denied_bio_destination(-1003, "example_seller"));
        for chat in [-2001, 42, -1004, -1005] {
            assert!(!settings.denied_bio_destination(chat, "example_seller"));
        }
        for dest in invalid {
            assert!(!settings.denied_bio_destination(-1001, dest));
        }
        let debug = format!("{settings:?}").to_ascii_lowercase();
        assert!(!debug.contains(&hash("example_seller")));
    }

    #[test]
    fn bio_denylist_requires_account_scan_allowed_group_admin_and_active_enforcement() {
        let hash = crate::gate::verifier::digest("gate-bio-v1:example_seller");
        for (key, value, enabled) in [
            ("MODERATION_MODE_OVERRIDES", "-1001:off", false),
            ("MODERATION_MODE_OVERRIDES", "-1001:shadow", false),
            ("MODERATION_MODE_OVERRIDES", "-1001:confirmed", true),
            ("MODERATION_MODE_OVERRIDES", "-1001:enforce", true),
            ("ACCOUNT_SCAN", "false", false),
            ("ALLOWED_CHAT_IDS", "-1002", false),
            ("ALLOWED_CHAT_IDS", "", false),
            ("GATE_BIO_DENYLIST", "", false),
            ("ADMIN_CHAT_ID", "", false),
            ("ADMIN_CHAT_ID", "0", false),
            ("ADMIN_CHAT_ID", "-1001", false),
        ] {
            let settings = load(&[
                (key, value),
                ("GATE_BIO_DENYLIST", &hash),
                ("ALLOWED_CHAT_IDS", "-1001"),
                ("ADMIN_CHAT_ID", "-2001"),
            ])
            .unwrap();
            assert_eq!(settings.bio_denylist_enabled_for(-1001), enabled, "{key}={value}");
            assert_eq!(
                settings.denied_bio_destination(-1001, "example_seller"),
                enabled,
                "{key}={value}"
            );
        }
    }

    #[test]
    fn llm_feature_lists_require_explicit_negative_ids() {
        for key in ["LLM_BIO_CHAT_IDS", "LLM_MEDIA_CHAT_IDS", "LLM_BAN_CHAT_IDS"] {
            for invalid in ["*", "0", "42", "-1001,*", "-1001,0", "-1001,, -1002", "-1001,"] {
                assert!(matches!(
                    load(&[(key, invalid)]),
                    Err(SettingsError::Invalid { name, .. }) if name == key
                ));
            }
        }
        let settings = load(&[
            ("ADMIN_CHAT_ID", "42"),
            ("LLM_MODE", "assist"),
            ("MODERATION_MODE", "enforce"),
            ("LLM_BIO_CHAT_IDS", " -1001, -1002 "),
            ("LLM_MEDIA_CHAT_IDS", "-1002"),
            ("LLM_BAN_CHAT_IDS", "-1003"),
        ])
        .unwrap();
        assert!(settings.llm_bio_enabled_for(-1001));
        assert!(!settings.llm_media_enabled_for(-1001));
        assert!(settings.llm_bio_enabled_for(-1002));
        assert!(settings.llm_media_enabled_for(-1002));
        assert!(!settings.llm_ban_enabled_for(-1002));
        assert!(!settings.llm_bio_enabled_for(-1003));
        assert!(settings.llm_ban_enabled_for(-1003));
    }

    #[test]
    fn llm_features_respect_effective_modes_and_admin_boundaries() {
        let base = [
            ("LLM_MODE", "assist"),
            ("MODERATION_MODE", "off"),
            ("MODERATION_MODE_OVERRIDES", "-1001:enforce"),
            ("ADMIN_CHAT_ID", "-2001"),
            ("LLM_BIO_CHAT_IDS", "-1001"),
            ("LLM_MEDIA_CHAT_IDS", "-1001"),
            ("LLM_BAN_CHAT_IDS", "-1001"),
        ];
        for (key, value, expected) in [
            ("LLM_PROVIDER", "gemini", [true; 3]),
            ("LLM_PROVIDER", "openai", [false; 3]),
            ("LLM_MODE", "off", [false; 3]),
            ("LLM_MODE", "shadow", [true, true, false]),
            ("ACCOUNT_SCAN", "false", [false, true, true]),
            ("ADMIN_CHAT_ID", "", [false; 3]),
            ("ADMIN_CHAT_ID", "0", [false; 3]),
            ("ADMIN_CHAT_ID", "-1001", [false; 3]),
            ("ALLOWED_CHAT_IDS", "-1002", [false; 3]),
            ("MODERATION_MODE_OVERRIDES", "-1001:off", [false; 3]),
            ("MODERATION_MODE_OVERRIDES", "-1001:shadow", [true, true, false]),
            ("MODERATION_MODE_OVERRIDES", "-1001:confirmed", [true, true, false]),
        ] {
            let mut pairs = vec![(key, value)];
            pairs.extend(base);
            let settings = load(&pairs).unwrap();
            assert_eq!(
                [
                    settings.llm_bio_enabled_for(-1001),
                    settings.llm_media_enabled_for(-1001),
                    settings.llm_ban_enabled_for(-1001),
                ],
                expected,
                "{key}={value}"
            );
        }
    }

    #[test]
    fn profile_attribution_targets_only_the_configured_shadow_chat() {
        assert!(!load(&[]).unwrap().is_profile_attribution_test_chat(-1001));
        assert!(
            !load(&[
                ("PROFILE_ATTRIBUTION_TEST_CHAT_ID", ""),
                ("PROBE_DELETE_ACTION", "kick"),
            ])
            .unwrap()
            .is_profile_attribution_test_chat(-1001)
        );

        let settings = load(&[
            ("PROFILE_ATTRIBUTION_TEST_CHAT_ID", "-1001"),
            ("ALLOWED_CHAT_IDS", "-1001,-1002,-1003"),
            ("ADMIN_CHAT_ID", "-2001"),
            ("MODERATION_MODE", "enforce"),
            ("MODERATION_MODE_OVERRIDES", "-1001:shadow"),
            ("SHARED_CONFIRMATION_GROUPS", "-1002,-1003"),
            ("PROBE_DELETE_CHAT_IDS", "-1002"),
        ])
        .unwrap();
        assert!(settings.is_profile_attribution_test_chat(-1001));
        assert!(!settings.is_profile_attribution_test_chat(-1002));
        assert!(!settings.is_profile_attribution_test_chat(-2001));
        assert_eq!(settings.moderation_mode_for(-1002), ModerationMode::Enforce);
        assert_eq!(settings.shared_confirmation_peers(-1002), [-1003]);
        assert!(settings.probe_delete_enabled_for(-1002));
    }

    #[test]
    fn rejects_misconfigured_profile_attribution_test_chats() {
        const NAME: &str = "PROFILE_ATTRIBUTION_TEST_CHAT_ID";
        for (key, value) in [
            (NAME, "0"),
            (NAME, "1001"),
            (NAME, "-1001,-1002"),
            ("ALLOWED_CHAT_IDS", ""),
            ("ALLOWED_CHAT_IDS", "-1002"),
            ("ADMIN_CHAT_ID", ""),
            ("ADMIN_CHAT_ID", "0"),
            ("ADMIN_CHAT_ID", "-1001"),
            ("MODERATION_MODE", "off"),
            ("MODERATION_MODE", "confirmed"),
            ("MODERATION_MODE", "enforce"),
            ("MODERATION_MODE_OVERRIDES", "-1001:enforce"),
            ("SHARED_CONFIRMATION_GROUPS", "-1002,-1003;-1001,-1004"),
            ("PROBE_DELETE_ACTION", "kick"),
            ("PROBE_DELETE_CHAT_IDS", "-1001"),
        ] {
            let result = load(&[
                (key, value),
                (NAME, "-1001"),
                ("ALLOWED_CHAT_IDS", "-1001,-1002,-1003,-1004"),
                ("ADMIN_CHAT_ID", "-2001"),
                ("MODERATION_MODE", "shadow"),
            ]);
            assert!(
                matches!(result, Err(SettingsError::Invalid { name: NAME, .. })),
                "{key}={value:?} unexpectedly produced {result:?}"
            );
        }
    }

    #[test]
    fn join_rule_raid_ban_ceiling_defaults_to_fifty_and_accepts_an_override() {
        let defaults = load(&[]).unwrap();
        assert!(
            format!("{defaults:?}").contains("join_rule_raid_ban_ceiling: 50"),
            "the raid ban ceiling must default to fifty and be visible in Settings Debug"
        );
        let configured = load(&[("JOIN_RULE_RAID_BAN_CEILING", "7")]).unwrap();
        assert!(format!("{configured:?}").contains("join_rule_raid_ban_ceiling: 7"));
    }

    #[test]
    fn join_rule_raid_ban_ceiling_rejects_nonpositive_or_invalid_values() {
        let key = "JOIN_RULE_RAID_BAN_CEILING";
        for invalid in ["", "0", "-1", "broken"] {
            assert!(
                matches!(load(&[(key, invalid)]), Err(SettingsError::Invalid { name, .. }) if name == key),
                "the raid ban ceiling must reject {invalid:?}"
            );
        }
    }

    #[test]
    fn raid_settings_require_positive_integers() {
        let defaults = load(&[]).unwrap();
        assert_eq!(defaults.raid_joins_per_minute, 10);
        assert_eq!(defaults.raid_joins_per_5_minutes, 15);
        assert_eq!(defaults.raid_min_resolved_outcomes, 10);
        assert_eq!(defaults.raid_max_pass_percent, 20);
        assert_eq!(defaults.raid_rate_limit_min_joins_per_minute, 5);
        assert_eq!(defaults.raid_min_seconds, 600);
        assert_eq!(defaults.raid_end_below_joins_per_5_minutes, 5);
        for key in [
            "RAID_JOINS_PER_MINUTE",
            "RAID_JOINS_PER_5_MINUTES",
            "RAID_MIN_RESOLVED_OUTCOMES",
            "RAID_RATE_LIMIT_MIN_JOINS_PER_MINUTE",
            "RAID_MIN_SECONDS",
            "RAID_END_BELOW_JOINS_PER_5_MINUTES",
        ] {
            for invalid in ["   ", "0", "-1", "broken"] {
                assert!(matches!(load(&[(key, invalid)]), Err(SettingsError::Invalid { name, .. }) if name == key));
            }
        }
    }

    #[test]
    fn raid_outcome_and_rate_limit_thresholds_accept_overrides() {
        let settings = load(&[
            ("RAID_MIN_RESOLVED_OUTCOMES", "12"),
            ("RAID_MAX_PASS_PERCENT", "0"),
            ("RAID_RATE_LIMIT_MIN_JOINS_PER_MINUTE", "7"),
        ])
        .unwrap();
        assert_eq!(settings.raid_min_resolved_outcomes, 12);
        assert_eq!(settings.raid_max_pass_percent, 0);
        assert_eq!(settings.raid_rate_limit_min_joins_per_minute, 7);

        let key = "RAID_MAX_PASS_PERCENT";
        assert_eq!(load(&[(key, "100")]).unwrap().raid_max_pass_percent, 100);
        for invalid in ["   ", "-1", "101", "broken"] {
            assert!(matches!(load(&[(key, invalid)]), Err(SettingsError::Invalid { name, .. }) if name == key));
        }
    }

    #[test]
    fn empty_raid_settings_use_defaults() {
        let keys = [
            "RAID_JOINS_PER_MINUTE",
            "RAID_JOINS_PER_5_MINUTES",
            "RAID_MIN_RESOLVED_OUTCOMES",
            "RAID_MAX_PASS_PERCENT",
            "RAID_RATE_LIMIT_MIN_JOINS_PER_MINUTE",
            "RAID_MIN_SECONDS",
            "RAID_END_BELOW_JOINS_PER_5_MINUTES",
        ];
        let failures: Vec<_> = keys
            .into_iter()
            .filter_map(|key| load(&[(key, "")]).err().map(|err| format!("{key}: {err}")))
            .collect();
        assert!(failures.is_empty(), "empty raid settings failed: {failures:#?}");

        let all_empty = load(&keys.map(|key| (key, ""))).unwrap();
        assert_eq!(all_empty.raid_joins_per_minute, 10);
        assert_eq!(all_empty.raid_joins_per_5_minutes, 15);
        assert_eq!(all_empty.raid_min_resolved_outcomes, 10);
        assert_eq!(all_empty.raid_max_pass_percent, 20);
        assert_eq!(all_empty.raid_rate_limit_min_joins_per_minute, 5);
        assert_eq!(all_empty.raid_min_seconds, 600);
        assert_eq!(all_empty.raid_end_below_joins_per_5_minutes, 5);
    }

    #[test]
    fn rejects_probation_durations_telegram_would_make_permanent() {
        for value in ["-1", "29", "31622401"] {
            assert!(matches!(
                load(&[("PROBATION_SECONDS", value)]),
                Err(SettingsError::Invalid {
                    name: "PROBATION_SECONDS",
                    ..
                })
            ));
        }
        for (value, seconds) in [("0", 0), ("30", 30), ("31622400", 31_622_400)] {
            assert_eq!(
                load(&[("PROBATION_SECONDS", value)]).unwrap().probation_seconds,
                seconds
            );
        }
    }

    #[test]
    fn loads_legacy_and_new_defaults() {
        let settings = load(&[]).unwrap();
        assert_eq!(settings.public_origin(), "https://example.test");
        assert_eq!(settings.cap_internal_url, "http://cap:3000");
        assert_eq!(settings.cap_site_key_name, "zeta-gate");
        assert_eq!(settings.cap_hashwx_difficulty, 1_000_000);
        assert_eq!(settings.cap_block_agents, "identified");
        assert_eq!(settings.cap_behavior, "report");
        assert_eq!(settings.db_path, "/data/gate.db");
        assert_eq!(settings.web_host, "0.0.0.0");
        assert_eq!(settings.web_port, 8080);
        assert_eq!(settings.verify_timeout, 300);
        assert_eq!(settings.review_timeout, 1800);
        assert_eq!(settings.initdata_max_age, 600);
        assert_eq!(settings.max_cap_attempts, 3);
        assert_eq!(settings.max_challenges_per_session, 12);
        assert_eq!(settings.ip_max_users_per_hour, 4);
        assert_eq!(settings.risk_fail_prefixes, DEFAULT_FAIL_PREFIXES);
        assert!(settings.risk_review_prefixes.is_empty());
        assert!(settings.trusted_proxy_cidrs.is_empty());
        assert!(settings.trust_cloudflare);
        assert!(!settings.require_cloudflare);
        assert!(settings.delete_service_messages);
        assert!(settings.legacy_initiator_allowed);
        assert_eq!(settings.kick_min_days, 30);
        assert_eq!(settings.kick_target_max_days, 30);
        assert_eq!(settings.log_level, "INFO");
        assert!(settings.chat_allowed(-1));

        assert!(settings.cap_detect_automated_interactions);
        assert_eq!(settings.max_redeems_per_session, 6);
        assert_eq!(settings.review_cards_per_chat_per_10min, 5);
        assert_eq!(settings.rate_limit_max_keys, 200_000);
        assert_eq!(settings.attest_mode, AttestMode::Log);
        assert!(settings.account_scan);
        assert_eq!(settings.probation_seconds, 86_400);
        assert!(settings.probation_allow_photos);
        assert_eq!(settings.moderation_mode, ModerationMode::Confirmed);
        assert_eq!(settings.group_language, Locale::ZhTw);
        assert!(settings.group_language_overrides.is_empty());
        assert_eq!(settings.admin_chat_id, None);
        assert_eq!(settings.llm_mode, LlmMode::Off);
        assert!(settings.llm_bio_chats.is_empty());
        assert!(settings.llm_media_chats.is_empty());
        assert!(settings.llm_ban_chats.is_empty());
        assert_eq!(settings.llm_provider, LlmProvider::Gemini);
        assert_eq!(settings.llm_combine, LlmCombine::Single);
        assert_eq!(settings.llm_daily_calls, 300);
        assert_eq!(settings.llm_timeout_ms, 1500);
        assert_eq!(settings.openai_api_key, None);
        assert_eq!(settings.gemini_api_key, None);
        assert_eq!(settings.llm_fallback_provider, Some(LlmProvider::OpenAi));
        assert_eq!(settings.llm_delete_threshold, 0.794_214_2);
        assert_eq!(settings.llm_review_threshold, 0.60);
    }

    #[test]
    fn judge_provider_overrides_preserve_single_and_fallback_only_configurations() {
        use LlmProvider::{Gemini, OpenAi};

        for (pairs, primary, fallback) in [
            (&[("LLM_PROVIDER", "openai")][..], OpenAi, None),
            (&[("LLM_PROVIDER", "gemini")][..], Gemini, None),
            (&[("LLM_FALLBACK_PROVIDER", "")][..], Gemini, None),
            (&[("LLM_FALLBACK_PROVIDER", "openai")][..], Gemini, Some(OpenAi)),
            (&[("LLM_FALLBACK_PROVIDER", " gemini ")][..], OpenAi, Some(Gemini)),
        ] {
            let settings = load(pairs).unwrap();
            assert_eq!(settings.llm_provider, primary, "{pairs:?}");
            assert_eq!(settings.llm_fallback_provider, fallback, "{pairs:?}");
            assert_eq!(
                (settings.llm_delete_threshold, settings.llm_review_threshold),
                primary.default_cuts(),
                "{pairs:?}"
            );
        }
        for provider in ["openai", "gemini"] {
            assert!(matches!(
                load(&[("LLM_PROVIDER", provider), ("LLM_FALLBACK_PROVIDER", provider)]),
                Err(SettingsError::Invalid {
                    name: "LLM_FALLBACK_PROVIDER",
                    ..
                })
            ));
        }
    }

    #[test]
    fn judge_cuts_default_per_provider_and_reject_bad_values() {
        let gemini = load(&[("LLM_PROVIDER", "gemini"), ("LLM_FALLBACK_PROVIDER", "openai")]).unwrap();
        assert_eq!(gemini.llm_fallback_provider, Some(LlmProvider::OpenAi));
        assert_eq!(
            (gemini.llm_delete_threshold, gemini.llm_review_threshold),
            (0.794_214_2, 0.60)
        );
        let custom = load(&[
            ("LLM_FALLBACK_PROVIDER", " gemini "),
            ("LLM_DELETE_THRESHOLD", "0.8"),
            ("LLM_REVIEW_THRESHOLD", " 0.5 "),
        ])
        .unwrap();
        assert_eq!(custom.llm_fallback_provider, Some(LlmProvider::Gemini));
        assert_eq!((custom.llm_delete_threshold, custom.llm_review_threshold), (0.8, 0.5));
        for (pairs, key) in [
            (&[("LLM_PROVIDER", "claude")][..], "LLM_PROVIDER"),
            (&[("LLM_FALLBACK_PROVIDER", "claude")][..], "LLM_FALLBACK_PROVIDER"),
            (&[("LLM_DELETE_THRESHOLD", "1.2")][..], "LLM_DELETE_THRESHOLD"),
            (&[("LLM_DELETE_THRESHOLD", "NaN")][..], "LLM_DELETE_THRESHOLD"),
            (&[("LLM_REVIEW_THRESHOLD", "-0.1")][..], "LLM_REVIEW_THRESHOLD"),
            (&[("LLM_REVIEW_THRESHOLD", "0.80")][..], "LLM_REVIEW_THRESHOLD"),
        ] {
            assert!(
                matches!(load(pairs), Err(SettingsError::Invalid { name, .. }) if name == key),
                "{pairs:?} was accepted"
            );
        }
    }

    #[test]
    fn preserves_python_bool_and_integer_rules() {
        for (input, expected) in [
            ("  YeS ", true),
            ("on", true),
            ("1", true),
            ("TRUE", true),
            ("nonsense", false),
            (" ", false),
            ("", true),
        ] {
            let settings = load(&[("TRUST_CLOUDFLARE", input)]).unwrap();
            assert_eq!(settings.trust_cloudflare, expected, "{input:?}");
        }
        let settings = load(&[
            ("ALLOWED_CHAT_IDS", " , -100 123, +3,3,, \t-42\t, +١𝟚 "),
            ("WEB_PORT", " 8_080 "),
            ("IP_MAX_USERS_PER_HOUR", "-1"),
        ])
        .unwrap();
        assert_eq!(settings.allowed_chat_ids, [-100_123, 3, -42, 12].into_iter().collect());
        assert!(settings.chat_allowed(-42));
        assert!(!settings.chat_allowed(42));
        assert_eq!(settings.web_port, 8080);
        assert_eq!(settings.ip_max_users_per_hour, -1);
        assert!(matches!(
            load(&[("ALLOWED_CHAT_IDS", "1,broken")]),
            Err(SettingsError::Invalid {
                name: "ALLOWED_CHAT_IDS",
                ..
            })
        ));
        assert!(matches!(
            load(&[("WEB_PORT", "   ")]),
            Err(SettingsError::Invalid { name: "WEB_PORT", .. })
        ));
        assert!(matches!(
            load(&[("BOT_TOKEN", "")]),
            Err(SettingsError::Missing("BOT_TOKEN"))
        ));
    }

    #[test]
    fn extends_prefixes_and_can_disable_built_ins() {
        let settings = load(&[
            ("RISK_FAIL_PREFIXES", " local:, ,bad_ "),
            ("RISK_REVIEW_PREFIXES", " needs_review, "),
        ])
        .unwrap();
        assert_eq!(
            settings.risk_fail_prefixes[..DEFAULT_FAIL_PREFIXES.len()],
            *DEFAULT_FAIL_PREFIXES
        );
        assert_eq!(
            settings.risk_fail_prefixes[DEFAULT_FAIL_PREFIXES.len()..],
            ["local:", "bad_"]
        );
        assert_eq!(settings.risk_review_prefixes, ["needs_review"]);
        let settings = load(&[("RISK_FAIL_DEFAULTS", " false "), ("RISK_FAIL_PREFIXES", " local: ")]).unwrap();
        assert!(!settings.risk_fail_defaults);
        assert_eq!(settings.risk_fail_prefixes, ["local:"]);
    }

    #[test]
    fn parses_and_canonicalizes_proxy_networks() {
        let settings = load(&[(
            "TRUSTED_PROXY_CIDRS",
            " 192.0.2.75/24, , 2001:db8::1234/64, 198.51.100.2, 203.0.113.7/0.0.0.255 ",
        )])
        .unwrap();
        assert_eq!(
            settings
                .trusted_proxy_cidrs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["192.0.2.0/24", "2001:db8::/64", "198.51.100.2/32", "203.0.113.0/24"]
        );
        assert!(matches!(
            load(&[("TRUSTED_PROXY_CIDRS", "192.0.2.0/33")]),
            Err(SettingsError::Invalid {
                name: "TRUSTED_PROXY_CIDRS",
                ..
            })
        ));
    }

    #[test]
    fn parses_mode_overrides_and_redacts_debug() {
        let settings = load(&[
            ("ADMIN_CHAT_ID", " -100123 "),
            ("ATTEST_MODE", "off"),
            ("MODERATION_MODE", "enforce"),
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
            ("LLM_COMBINE", "mean"),
            ("OPENAI_API_KEY", "openai-example-key"),
            ("GEMINI_API_KEY", "gemini-example-key"),
        ])
        .unwrap();
        assert_eq!(settings.admin_chat_id, Some(-100123));
        assert_eq!(settings.attest_mode, AttestMode::Off);
        assert_eq!(settings.moderation_mode, ModerationMode::Enforce);
        assert_eq!(settings.llm_mode, LlmMode::Assist);
        assert_eq!(settings.llm_provider, LlmProvider::Gemini);
        assert_eq!(settings.llm_combine, LlmCombine::Mean);
        assert_eq!(settings.openai_api_key.as_deref(), Some("openai-example-key"));
        assert_eq!(settings.gemini_api_key.as_deref(), Some("gemini-example-key"));
        let debug = format!("{settings:?}");
        for secret in [
            "test-bot-token",
            "test-cap-key",
            "openai-example-key",
            "gemini-example-key",
        ] {
            assert!(!debug.contains(secret));
        }
        assert!(matches!(
            load(&[("ATTEST_MODE", "enforce")]),
            Err(SettingsError::Invalid {
                name: "ATTEST_MODE",
                ..
            })
        ));
    }

    #[test]
    fn learner_settings_are_independent_validate_the_window_and_clamp_timeout() {
        let defaults = load(&[]).unwrap();
        assert!(!defaults.learner_on);
        assert!(defaults.learner_profile_signals);
        assert_eq!(
            (
                defaults.learner_interval_hours,
                defaults.learner_shadow_hours,
                defaults.learner_min_senders,
                defaults.learner_lookback_days,
                defaults.learner_daily_calls,
                defaults.learner_cards_per_hour,
                defaults.learner_profile_lookups_per_hour,
                defaults.learner_trusted_sample_per_day,
                defaults.learner_timeout_ms
            ),
            (6, 72, 3, 14, 8, 10, 180, 120, 120_000)
        );
        assert_eq!(
            load(&[("LEARNER_TRUSTED_SAMPLE_PER_DAY", "30")])
                .unwrap()
                .learner_trusted_sample_per_day,
            30
        );
        assert_eq!(defaults.learner_new_account_id_cutoff, 8_000_000_000);
        let configured = load(&[
            ("LEARNER_MODE", "on"),
            ("OPENAI_API_KEY", "fake"),
            ("ADMIN_CHAT_ID", "-123"),
            ("LEARNER_DAILY_CALLS", "-1"),
            ("LEARNER_CARDS_PER_HOUR", "0"),
            ("LEARNER_PROFILE_LOOKUPS_PER_HOUR", "0"),
            ("LEARNER_TRUSTED_SAMPLE_PER_DAY", "0"),
            ("LEARNER_NEW_ACCOUNT_ID_CUTOFF", "9000000000"),
            ("LEARNER_PROFILE_SIGNALS", "off"),
            ("LEARNER_TIMEOUT_MS", "999999"),
        ])
        .unwrap();
        assert_eq!(configured.learner_credentials(), Some((-123, "fake")));
        assert_eq!(configured.llm_mode, LlmMode::Off);
        assert_eq!(configured.learner_daily_calls, -1);
        assert_eq!(configured.learner_cards_per_hour, 0);
        assert_eq!(configured.learner_profile_lookups_per_hour, 0);
        assert_eq!(configured.learner_trusted_sample_per_day, 0);
        assert_eq!(configured.learner_new_account_id_cutoff, 9_000_000_000);
        assert!(!configured.learner_profile_signals);
        assert_eq!(configured.learner_timeout_ms, 300_000);
        assert!(
            load(&[("LEARNER_MODE", "on"), ("ADMIN_CHAT_ID", "-123")])
                .unwrap()
                .learner_credentials()
                .is_none()
        );
        for (name, value) in [
            ("LEARNER_MODE", "true"),
            ("LEARNER_PROFILE_SIGNALS", "true"),
            ("LEARNER_LOOKBACK_DAYS", "31"),
            ("LEARNER_LOOKBACK_DAYS", "0"),
            ("LEARNER_INTERVAL_HOURS", "0"),
            ("LEARNER_MIN_SENDERS", "-3"),
            ("LEARNER_NEW_ACCOUNT_ID_CUTOFF", "0"),
            ("LEARNER_NEW_ACCOUNT_ID_CUTOFF", "-1"),
            ("LEARNER_NEW_ACCOUNT_ID_CUTOFF", "invalid"),
            ("LEARNER_NEW_ACCOUNT_ID_CUTOFF", ""),
        ] {
            assert!(matches!(load(&[(name,value)]),Err(SettingsError::Invalid { name:invalid,.. }) if invalid==name));
        }
    }

    #[test]
    fn join_rules_switch_defaults_to_auto_and_rejects_other_values() {
        let defaults = load(&[]).unwrap();
        assert_eq!(defaults.join_rules, JoinRulesMode::Auto);
        assert!(!defaults.join_rule_learning());
        for (value, mode) in [
            ("auto", JoinRulesMode::Auto),
            ("shadow", JoinRulesMode::Shadow),
            ("off", JoinRulesMode::Off),
        ] {
            let configured = load(&[("LEARNER_MODE", "on"), ("JOIN_RULES", value)]).unwrap();
            assert_eq!(configured.join_rules, mode);
            assert_eq!(configured.join_rule_learning(), mode != JoinRulesMode::Off);
        }
        for invalid in ["", "active"] {
            assert!(matches!(
                load(&[("JOIN_RULES", invalid)]),
                Err(SettingsError::Invalid { name: "JOIN_RULES", .. })
            ));
        }
    }
}
