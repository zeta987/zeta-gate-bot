//! One bounded request on stdin. Never start a second poller, register commands or
//! accept operations from HTTP, group messages or callback data.

mod join_names;
mod originals;

use std::io::Read;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

use super::*;
use crate::judge::{JudgeInput, JudgeOutcome};
use crate::model::{Authored, TextEntity};
use crate::teaching::Scope;
use crate::{judge, moderation, spam, teaching};

// An operator can reproduce Telegram's visible URL boundaries, never a hidden link target.
#[derive(Deserialize)]
#[serde(untagged)]
enum Original {
    Text(i64, String),
    WithUrls(i64, String, Vec<(usize, usize)>),
}

impl Original {
    fn into_sample(self) -> Result<(i64, Authored), Error> {
        let (id, text, spans) = match self {
            Self::Text(id, text) => (id, text, Vec::new()),
            Self::WithUrls(id, text, spans) if !spans.is_empty() && spans.len() <= 100 => (id, text, spans),
            Self::WithUrls(..) => return Err(invalid("invalid URL count")),
        };
        // The backfill validates the spans against the original UTF-16 text.
        let entities = spans
            .into_iter()
            .map(|(offset, length)| TextEntity {
                kind: "url".into(),
                offset,
                length,
                ..Default::default()
            })
            .collect();
        Ok((
            id,
            Authored {
                text,
                entities,
                ..Default::default()
            },
        ))
    }
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    AvatarBackfill {
        #[serde(default)]
        apply: bool,
    },
    JoinNames(join_names::Options),
    EmojiObservations(join_names::Options),
    Originals {
        #[serde(default)]
        originals: Vec<Original>,
        #[serde(default)]
        apply: bool,
    },
    Templates {
        originals: Vec<Original>,
        #[serde(default)]
        apply: bool,
    },
    ProfileScore {
        chat: i64,
        card: i64,
        bio: String,
    },
    ProfileTeach {
        chat: i64,
        card: i64,
        bio: String,
        owner_sample: i64,
        #[serde(default)]
        apply: bool,
    },
    Nominate {
        actor: i64,
        chat: i64,
        group: char,
        targets: Vec<(u8, i64)>,
    },
}

fn invalid(reason: &'static str) -> Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason).into()
}

fn request(input: impl Read) -> Result<Request, Error> {
    let mut bytes = Vec::new();
    input.take(1_048_577).read_to_end(&mut bytes)?;
    if bytes.len() > 1_048_576 {
        return Err(invalid("maintenance input too large"));
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid("expected one valid maintenance request"))
}

pub async fn maintain() -> Result<(), Error> {
    let request = request(io::stdin().lock())?;
    let settings = Arc::new(Settings::from_env()?);
    if let Request::AvatarBackfill { apply } = request {
        let db = Db::for_maintenance(Path::new(&settings.db_path)).await?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let bot = if apply {
            Some(telegram_bot(&settings, http_client()?).await?)
        } else {
            None
        };
        let result = crate::avatar::backfill(settings, &db, bot.as_ref(), clock.as_ref()).await?;
        db.close().await?;
        println!("{result}");
        return Ok(());
    }
    if let Request::JoinNames(options) = request {
        let result = join_names::run(&settings, SystemClock.unix_seconds(), options)?;
        println!("{result}");
        return Ok(());
    }
    if let Request::EmojiObservations(options) = request {
        let result = join_names::emoji_observations(&settings, SystemClock.unix_seconds(), options)?;
        println!("{result}");
        return Ok(());
    }
    let scope = Scope::configured(&settings).ok_or_else(|| invalid("no shared review pool"))?;
    // Preview must never open the ordinary read/write maintenance connection.
    if let Request::Originals { originals, apply } = request {
        let result = originals::run(Path::new(&settings.db_path), &scope, originals, apply)?;
        println!("{result}");
        return Ok(());
    }
    let db = Db::for_maintenance(Path::new(&settings.db_path)).await?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let result = match request {
        Request::AvatarBackfill { .. }
        | Request::JoinNames(_)
        | Request::EmojiObservations(_)
        | Request::Originals { .. } => unreachable!(),
        Request::Templates { originals, apply } => {
            let originals = originals
                .into_iter()
                .map(Original::into_sample)
                .collect::<Result<_, _>>()?;
            let rows = db.backfill_teaching_templates(&scope, originals, apply).await?;
            json!({"apply":apply,"rows":rows})
        }
        Request::ProfileScore { chat, card, bio } => {
            if !settings.llm_bio_enabled_for(chat) || !crate::kick_history::enabled(&settings, chat) {
                return Err(invalid("profile assessment disabled"));
            }
            let review = db
                .confirmed_review(chat, scope.admin, card, bio.clone())
                .await?
                .ok_or_else(|| invalid("unverified or superseded profile"))?;
            let prepared = spam::prepare(&crate::model::Authored {
                text: bio,
                ..Default::default()
            });
            let now = clock.unix_seconds();
            let registry = db
                .registry_snapshot(chat, &prepared, moderation::allowlist(None, ""), now, None)
                .await?;
            let sample = teaching::bio_copy_match(&db, &settings, chat, &prepared.original, &registry, now)
                .await
                .map(|hit| hit.id);
            let context = review.context(sample.is_some());
            let input = JudgeInput {
                text: prepared.original,
                ..Default::default()
            };
            let http = http_builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(Error::HttpClient)?;
            let judge = judge::build(&settings, db.clone(), clock, http).ok_or_else(|| invalid("judge disabled"))?;
            let verdict = judge.assess_kick(&input, &context, None).await;
            let mut result = json!({"matched_sample":sample,"scored_only":true});
            if let JudgeOutcome::Verdict { provider, p_spam } = verdict {
                result["provider"] = json!(provider);
                result["p_spam"] = json!(p_spam);
            } else {
                result["outcome"] = Value::from(if matches!(verdict, JudgeOutcome::Refused { .. }) {
                    "refused"
                } else {
                    "no_opinion"
                });
            }
            result
        }
        Request::ProfileTeach {
            chat,
            card,
            bio,
            owner_sample,
            apply,
        } => {
            if !settings.llm_bio_enabled_for(chat) || !crate::kick_history::enabled(&settings, chat) {
                return Err(invalid("profile assessment disabled"));
            }
            let review = db
                .confirmed_review(chat, scope.admin, card, bio.clone())
                .await?
                .ok_or_else(|| invalid("unverified or superseded profile"))?;
            let bot = telegram_bot(&settings, http_client()?).await?;
            let source = bot.get_chat(chat).await?;
            let member = bot.get_chat_member(chat, review.user).await?;
            if source.kind != "supergroup"
                || source.id != chat
                || member.user.id != review.user
                || member.user.raw["is_bot"] != false
                || member.status != "kicked"
            {
                return Err(invalid("no current confirmed ban"));
            }
            let mut allowed = moderation::allowlist(source.username.as_deref(), &bot.username);
            for name in member.user.username.iter().map(String::as_str).chain(
                source.raw["active_usernames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            ) {
                allowed.insert(name.trim_start_matches('@').to_ascii_lowercase());
            }
            let prepared = spam::prepare(&Authored {
                text: bio,
                ..Default::default()
            });
            let now = clock.unix_seconds();
            let registry = db.registry_snapshot(chat, &prepared, allowed, now, None).await?;
            let candidate = crate::bot::rotated_bio_sample(&db, &scope, &prepared.original, &registry, now)
                .await
                .filter(|(_, id)| *id == owner_sample)
                .ok_or_else(|| invalid("no eligible rotated owner copy"))?;
            let (score, stored) = review
                .teach_cached(&db, &scope, &prepared, candidate, settings.llm_review_threshold, apply)
                .await?
                .ok_or_else(|| invalid("missing, stale or ineligible cached assessment"))?;
            json!({"owner_sample":owner_sample,"p_spam":score,"apply":apply,"stored":stored})
        }
        Request::Nominate {
            actor,
            chat,
            group,
            targets,
        } => {
            if !scope.chats.contains(&chat) {
                return Err(invalid("source outside review pool"));
            }
            let http = http_client()?;
            let cap = cap_client(&settings, http.clone())?;
            let bot = telegram_bot(&settings, http).await?;
            let verifier = Arc::new(Verifier::new(
                bot.clone(),
                db.clone(),
                cap,
                settings.clone(),
                clock.clone(),
            ));
            let dispatcher = Dispatcher::new(verifier, bot, db.clone(), settings, clock);
            let (batch, message) = dispatcher
                .send_nominated_sweep(actor, chat, group, &targets)
                .await
                .map_err(io::Error::other)?;
            json!({"batch":batch,"message":message,"group":group,"count":targets.len()})
        }
    };
    println!("{result}");
    db.close().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_defaults_to_preview_and_has_no_disciplinary_operation() {
        let raw = br#"{"operation":"originals"}"#;
        assert!(matches!(
            request(&raw[..]),
            Ok(Request::Originals { originals, apply: false }) if originals.is_empty()
        ));
        let raw = br#"{"operation":"templates","originals":[[1,"example"]]}"#;
        assert!(matches!(request(&raw[..]), Ok(Request::Templates { apply: false, .. })));
        for invalid in [
            r#"{"operation":"ban"}"#,
            r#"{"operation":"nominate","group":"A","actor":1,"chat":-100111,"targets":[[1,42]],"selected":true}"#,
            r#"{"operation":"templates","originals":[]} {}"#,
        ] {
            assert!(request(invalid.as_bytes()).is_err());
        }
    }

    #[test]
    fn maintenance_carries_url_offsets_without_accepting_link_targets() {
        let raw = r#"{"operation":"templates","originals":[[1,"plain"],[2,"💡 example.org",[[3,11]]]]}"#;
        let Request::Templates { originals, .. } = request(raw.as_bytes()).unwrap() else {
            panic!()
        };
        let rows: Vec<_> = originals.into_iter().map(|x| x.into_sample().unwrap()).collect();
        assert!(rows[0].1.entities.is_empty());
        let url = &rows[1].1.entities[0];
        assert_eq!((url.offset, url.length, url.kind.as_str()), (3, 11, "url"));
        assert!(url.url.is_none() && url.user_id.is_none());
        assert!(
            request(br#"{"operation":"templates","originals":[[2,"label",[[0,5,"https://example.org"]]]]}"#.as_slice())
                .is_err()
        );
        for spans in [vec![], vec![(3, 11); 101]] {
            assert!(
                Original::WithUrls(1, "💡 example.org".into(), spans)
                    .into_sample()
                    .is_err()
            );
        }
    }
}
