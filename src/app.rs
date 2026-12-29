//! Process wiring for the Telegram poller and the verification web server.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use std::{env, io};

mod maintenance;
pub use maintenance::maintain;

use reqwest::Client;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;
use tracing::level_filters::LevelFilter;

use crate::bot::{Dispatcher, missing_rights, texts};
use crate::clock::{Clock, SystemClock};
use crate::config::{Settings, SettingsError, parse_decimal_i64};
use crate::db::Db;
use crate::error::Error;
use crate::gate::{
    capd::{CapClient, CapConfig},
    verifier::Verifier,
};
use crate::locale::Locale;
use crate::tg::{
    Bot,
    http::HttpTelegram,
    poll,
    types::{BotCommand, BotCommandScope, BotSettings},
};

const POLL_SECONDS: u64 = 10;
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(30);

pub(crate) fn http_client() -> Result<Client, Error> {
    http_builder().build().map_err(Error::HttpClient)
}

fn http_builder() -> reqwest::ClientBuilder {
    Client::builder().connect_timeout(Duration::from_secs(5)).no_proxy()
}

fn web_port(port: Option<i64>) -> Result<u16, SettingsError> {
    port.and_then(|value| value.try_into().ok())
        .ok_or(SettingsError::Invalid {
            name: "WEB_PORT",
            expected: "an integer TCP port from 0 to 65535",
        })
}

/// The healthcheck requires no bot or capd credentials.
pub async fn healthcheck() -> Result<(), Error> {
    let port = match env::var("WEB_PORT") {
        Ok(value) if !value.is_empty() => web_port(parse_decimal_i64(&value))?,
        Ok(_) | Err(env::VarError::NotPresent) => 8080,
        Err(env::VarError::NotUnicode(_)) => return Err(SettingsError::NonUnicode("WEB_PORT").into()),
    };
    check_health_at(port).await
}

async fn check_health_at(port: u16) -> Result<(), Error> {
    let status = http_client()?
        .get(format!("http://127.0.0.1:{port}/healthz"))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(Error::Healthcheck)?
        .status();
    if status.is_success() {
        Ok(())
    } else {
        Err(Error::HealthcheckStatus(status))
    }
}

pub async fn run() -> Result<(), Error> {
    let settings = Arc::new(Settings::from_env()?);
    init_logging(&settings.log_level)?;
    let denied_chats = settings.active_bio_denylist_chats();
    if denied_chats > 0 {
        tracing::info!(chats = denied_chats, "profile denylist enabled");
    }
    let pool_sizes: Vec<_> = settings.shared_confirmation_groups.iter().map(Vec::len).collect();
    tracing::info!(pools = pool_sizes.len(), chats_per_pool = ?pool_sizes, "shared confirmation pools");
    for (index, pool) in settings.shared_confirmation_groups.iter().enumerate() {
        let off = pool
            .iter()
            .filter(|&&id| settings.moderation_mode_for(id) == crate::config::ModerationMode::Off)
            .count();
        if off != 0 {
            tracing::warn!(
                pool = index + 1,
                chats_off = off,
                "shared confirmation pool contains chats with moderation off"
            );
        }
    }

    let signal = shutdown_signal();
    tokio::pin!(signal);
    let (db, cap, bot, listener) = tokio::select! {
        biased;
        result = &mut signal => return result.map_err(Error::from),
        result = start_services(&settings) => result?,
    };
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let verifier = Arc::new(Verifier::new(
        bot.clone(),
        db.clone(),
        cap.clone(),
        settings.clone(),
        clock.clone(),
    ));
    let active_raids = verifier.active_raids().await?.len();
    if active_raids != 0 {
        tracing::info!(active_raids, "restored active raid mode from the database");
    }
    let dispatcher = Dispatcher::new(
        verifier.clone(),
        bot.clone(),
        db.clone(),
        settings.clone(),
        clock.clone(),
    );
    // The judge stays off (and logs why) unless LLM_MODE is on and the provider key is present.
    // Never forward manually selected samples or the API key to a redirect target.
    let judge_http = http_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(Error::HttpClient)?;
    let dispatcher = match crate::judge::build(&settings, db.clone(), clock.clone(), judge_http) {
        Some(judge) => dispatcher.with_judge(judge),
        None => dispatcher,
    };
    let (profile_queue, profile_task) = match crate::learner_features::launch(
        settings.clone(),
        db.clone(),
        bot.clone(),
        verifier.clone(),
        clock.clone(),
    ) {
        Some((queue, task)) => (Some(queue), Some(task)),
        None => (None, None),
    };
    let dispatcher = if let Some(queue) = &profile_queue {
        dispatcher.with_profile_queue(queue.clone())
    } else {
        dispatcher
    };
    let avatar_task = crate::avatar::launch(
        profile_queue.as_deref(),
        settings.clone(),
        db.clone(),
        bot.clone(),
        clock.clone(),
        Arc::downgrade(&verifier),
    )
    .await;
    let (dispatcher, learner_task) = match crate::learner::launch(
        settings.clone(),
        db.clone(),
        clock.clone(),
        bot.clone(),
        crate::learner::OPENAI_BASE_URL,
        profile_queue,
        verifier.join_language_counter(),
    ) {
        Some((sender, task)) => (dispatcher.with_learner(sender), Some(task)),
        None => (dispatcher, None),
    };
    let sources: Vec<_> = settings
        .allowed_chat_ids
        .iter()
        .copied()
        .filter(|&chat| chat < 0 && Some(chat) != settings.admin_chat_id)
        .collect();
    let active = |enabled: fn(&Settings, i64) -> bool| sources.iter().filter(|&&id| enabled(&settings, id)).count();
    tracing::info!(
        sources = sources.len(),
        enforce = active(|s, id| s.moderation_mode_for(id) == crate::config::ModerationMode::Enforce),
        hq_off = settings.admin_chat_id.is_some_and(|chat| settings.moderation_mode_for(chat) == crate::config::ModerationMode::Off),
        bio = active(Settings::llm_bio_enabled_for),
        media = active(Settings::llm_media_enabled_for),
        ban = active(Settings::llm_ban_enabled_for),
        ban_floor = settings.llm_delete_threshold.max(crate::moderation::BAN_FLOOR),
        join_rules = ?settings.join_rules,
        learner = learner_task.is_some(),
        profile_worker = profile_task.is_some(),
        "decision policy active"
    );
    let (router, limiter) = crate::web::router_and_limiter(settings.clone(), verifier.clone(), cap, db.clone(), clock);
    let (stop, shutdown) = watch::channel(false);
    let (first_batch_ready, first_batch) = oneshot::channel();

    if settings.trust_cloudflare && settings.trusted_proxy_cidrs.is_empty() {
        tracing::warn!("TRUSTED_PROXY_CIDRS is empty: X-Forwarded-For is trusted from any private peer");
    }
    tracing::info!(address = %listener.local_addr()?, "verification web server listening");
    let mut services = JoinSet::new();
    services.spawn({
        let shutdown = shutdown.clone();
        async move {
            axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(wait_for_stop(shutdown))
                .await?;
            Ok("web server")
        }
    });
    let cap_task = tokio::spawn(bootstrap_cap(verifier.clone()));
    let sweeper = tokio::spawn({
        let verifier = verifier.clone();
        let dispatcher = dispatcher.clone();
        async move {
            if first_batch.await.is_ok() {
                tokio::join!(verifier.run_sweeper(Duration::from_secs(5)), async {
                    loop {
                        dispatcher.sweep_probes().await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                });
            }
        }
    });
    let rate_sweeper = tokio::spawn(async move { limiter.run_sweeper().await });
    services.spawn({
        let dispatcher = dispatcher.clone();
        let settings = settings.clone();
        async move {
            tokio::select! {
                biased;
                _ = wait_for_stop(shutdown.clone()) => return Ok("Telegram poller"),
                () = configure_bot(&bot, &settings) => {}
            }
            tracing::info!(bot = %bot.username, "Telegram polling started");
            poll::run_with_startup_barrier(&bot, POLL_SECONDS, shutdown, Some(first_batch_ready), move |update| {
                let dispatcher = dispatcher.clone();
                async move { dispatcher.dispatch(update).await }
            })
            .await;
            Ok("Telegram poller")
        }
    });

    let outcome = tokio::select! {
        result = &mut signal => result.map_err(Error::from),
        result = services.join_next() => match result.expect("two services were started") {
            Ok(Ok(service)) => Err(Error::ServiceStopped(service)),
            Ok(Err(error)) => Err(Error::Io(error)),
            Err(error) => Err(error.into()),
        }
    };

    stop.send_replace(true);
    cap_task.abort();
    sweeper.abort();
    rate_sweeper.abort();
    if let Some(task) = &learner_task {
        task.abort();
    }
    if let Some(task) = &profile_task {
        task.abort();
    }
    if let Some(task) = avatar_task {
        task.abort();
        let _ = task.await;
    }
    if tokio::time::timeout(SHUTDOWN_LIMIT, async { while services.join_next().await.is_some() {} })
        .await
        .is_err()
    {
        tracing::warn!("shutdown timed out while draining service tasks");
        services.shutdown().await;
    }
    let _ = tokio::join!(cap_task, sweeper, rate_sweeper);
    if let Some(task) = learner_task {
        let _ = task.await;
    }
    if let Some(task) = profile_task {
        let _ = task.await;
    }
    dispatcher.stop_kick_teaching().await;
    verifier.cancel_background().await;
    let closed = db.close().await.map_err(Error::from);
    outcome.and(closed)
}

fn cap_client(settings: &Settings, http: Client) -> Result<Arc<CapClient>, Error> {
    let cap = CapClient::new(
        http,
        CapConfig {
            base_url: settings.cap_internal_url.clone(),
            admin_key: settings.cap_admin_key.clone(),
            key_name: settings.cap_site_key_name.clone(),
            public_origin: settings.public_origin().to_owned(),
            hashwx_difficulty: settings.cap_hashwx_difficulty,
            block_agents: settings.cap_block_agents.clone(),
            behavior: settings.cap_behavior.clone(),
            detect_automated_interactions: settings.cap_detect_automated_interactions,
        },
    )?;
    Ok(Arc::new(cap))
}

async fn telegram_bot(settings: &Settings, http: Client) -> Result<Bot, Error> {
    let api = Arc::new(HttpTelegram::new(http, settings.bot_token.clone()));
    let identity = Bot::new(api.clone(), 0, "").get_me().await?;
    let username = identity
        .username
        .filter(|name| !name.is_empty())
        .ok_or(Error::BotUsername)?;
    Ok(Bot::new(api, identity.id, username))
}

async fn start_services(settings: &Settings) -> Result<(Db, Arc<CapClient>, Bot, TcpListener), Error> {
    let http = http_client()?;
    let cap = cap_client(settings, http.clone())?;
    let db = Db::open(&settings.db_path).await?;
    let bot = telegram_bot(settings, http).await?;
    let address = (settings.web_host.as_str(), web_port(Some(settings.web_port))?);
    let listener = TcpListener::bind(address).await?;
    Ok((db, cap, bot, listener))
}

async fn bootstrap_cap(verifier: Arc<Verifier>) {
    let mut delay = 5;
    loop {
        match verifier.bootstrap_cap().await {
            Ok(()) => {
                tracing::info!("capd is ready");
                return;
            }
            Err(error) => tracing::warn!(%error, delay, "capd bootstrap failed"),
        }
        tokio::time::sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(120);
    }
}

async fn configure_bot(bot: &Bot, settings: &Settings) {
    let group = [
        BotCommand {
            command: "kick",
            description: texts::COMMAND_KICK,
        },
        BotCommand {
            command: "unban",
            description: texts::COMMAND_UNBAN,
        },
        BotCommand {
            command: "help",
            description: texts::COMMAND_HELP_GROUP,
        },
    ];
    let private = [BotCommand {
        command: "help",
        description: texts::COMMAND_HELP_PRIVATE,
    }];
    let configured: Result<(), crate::tg::TgError> = async {
        bot.set_my_commands(&group, BotCommandScope::AllGroupChats).await?;
        bot.set_my_commands(&private, BotCommandScope::AllPrivateChats).await?;
        bot.set_my_settings(&BotSettings {
            supports_join_request_queries: Some(true),
        })
        .await?;
        Ok(())
    }
    .await;
    if let Err(error) = configured {
        tracing::warn!(%error, "Telegram bot setup failed");
    }
    if let Some(chat_id) = settings.admin_chat_id.filter(|&id| id != 0) {
        let mut admin = if chat_id < 0 { group.to_vec() } else { private.to_vec() };
        if chat_id < 0 {
            admin.extend(texts::commands::raid(true));
        }
        let teaching = crate::teaching::Scope::configured(settings);
        if teaching.is_some() {
            admin.extend(texts::commands::TEACHING);
        }
        // Group learner commands pass through the managed-chat gate in dispatch.
        if settings.learner_on && (chat_id > 0 || settings.chat_allowed(chat_id)) {
            admin.extend([
                BotCommand {
                    command: "digest",
                    description: texts::COMMAND_DIGEST,
                },
                BotCommand {
                    command: "learned",
                    description: texts::COMMAND_LEARNED,
                },
            ]);
        }
        admin.extend([
            BotCommand {
                command: "sweep",
                description: texts::COMMAND_SWEEP,
            },
            BotCommand {
                command: "sweepstatus",
                description: "查看成員巡查結果（輸入巡查編號）",
            },
        ]);
        match bot.set_my_commands(&admin, BotCommandScope::Chat { chat_id }).await {
            Ok(true) => {
                if let Some(scope) = teaching {
                    tracing::info!(sources = scope.chats.len(), "review teaching commands registered");
                }
            }
            Ok(false) => tracing::warn!(chat_id, "Telegram declined admin-chat command registration"),
            Err(error) => {
                tracing::warn!(chat_id, error = %error.code, "Telegram admin-chat command registration failed")
            }
        }
    }
    // Telegram selects one scope, so keep the ordinary group commands here too.
    // The review chat's more specific menu includes its own cross-group variants.
    let mut moderators = group.to_vec();
    moderators.extend(texts::commands::raid(false));
    match bot
        .set_my_commands(&moderators, BotCommandScope::AllChatAdministrators)
        .await
    {
        Ok(true) => {}
        Ok(false) => tracing::warn!("Telegram declined group administrator command registration"),
        Err(error) => tracing::warn!(error = %error.code, "Telegram group administrator command registration failed"),
    }
    for &chat_id in &settings.allowed_chat_ids {
        match bot.get_chat_member(chat_id, bot.id).await {
            Ok(member) if member.status == "administrator" => {
                let missing = missing_rights(&member);
                if missing.is_empty() {
                    tracing::info!(chat_id, "Telegram chat ready");
                } else {
                    tracing::warn!(chat_id, ?missing, "bot lacks administrator rights");
                }
            }
            Ok(member) => tracing::warn!(chat_id, status = %member.status, "bot is not a Telegram chat administrator"),
            Err(error) => tracing::warn!(chat_id, %error, "Telegram chat is not reachable"),
        }
    }
    for (language_code, locale) in [
        (None, settings.group_language),
        (Some("en"), Locale::En),
        (Some("ja"), Locale::Ja),
        (Some("ru"), Locale::Ru),
        (Some("zh"), Locale::from_telegram("zh", settings.group_language)),
    ] {
        let description = texts::group(locale).bot_description;
        let language = language_code.unwrap_or("default");
        match bot.set_my_description(description, language_code).await {
            Ok(true) => {}
            Ok(false) => tracing::warn!(language, "Telegram declined bot description registration"),
            Err(error) => tracing::warn!(language, error = %error.code, "Telegram bot description registration failed"),
        }
    }
}

fn init_logging(level: &str) -> Result<(), Error> {
    let level = match level {
        "NOTSET" => LevelFilter::TRACE,
        "DEBUG" => LevelFilter::DEBUG,
        "INFO" => LevelFilter::INFO,
        "WARN" | "WARNING" => LevelFilter::WARN,
        "ERROR" | "FATAL" | "CRITICAL" => LevelFilter::ERROR,
        _ => return Err(Error::LogLevel),
    };
    // Trace only this crate so third-party transport diagnostics cannot expose request URLs.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(format!("zeta_gate={level}")))
        .with_writer(io::stdout)
        .try_init();
    Ok(())
}

async fn wait_for_stop(mut stop: watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tg::testing::FakeTelegram;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn healthcheck_uses_the_loopback_health_endpoint_and_http_status() {
        let server = MockServer::start().await;
        let port = server.address().port();
        let healthy = Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        check_health_at(port).await.unwrap();
        drop(healthy);
        Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;
        assert!(matches!(
            check_health_at(port).await,
            Err(Error::HealthcheckStatus(reqwest::StatusCode::SERVICE_UNAVAILABLE))
        ));
    }

    #[tokio::test]
    async fn startup_registers_commands_and_checks_configured_chats() {
        let api = Arc::new(FakeTelegram::default());
        api.push_result(
            "getChatMember",
            Ok(json!({
                "status": "administrator", "can_invite_users": true,
                "can_delete_messages": true, "can_restrict_members": true
            })),
        );
        let bot = Bot::new(api.clone(), 5, "ExampleBot");
        let settings = Settings::from_pairs([
            ("BOT_TOKEN", "example"),
            ("CAP_ADMIN_KEY", "example"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("ALLOWED_CHAT_IDS", "-100123"),
        ])
        .unwrap();
        configure_bot(&bot, &settings).await;
        let calls = api.calls();
        assert_eq!(calls.len(), 10);
        assert_eq!(calls[0].0, "setMyCommands");
        assert_eq!(calls[0].1["scope"]["type"], "all_group_chats");
        assert_eq!(calls[0].1["commands"][0]["command"], "kick");
        assert_eq!(calls[1].0, "setMyCommands");
        assert_eq!(calls[1].1["scope"]["type"], "all_private_chats");
        assert_eq!(
            calls[2],
            (
                "setMySettings".to_owned(),
                json!({"supports_join_request_queries":true})
            )
        );
        assert_eq!(calls[3].0, "setMyCommands");
        assert_eq!(calls[3].1["scope"], json!({"type":"all_chat_administrators"}));
        let names: Vec<_> = calls[3].1["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|command| command["command"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            ["kick", "unban", "help", "raid", "raid_status", "raid_on", "raid_off"]
        );
        assert_eq!(
            calls[4],
            ("getChatMember".to_owned(), json!({"chat_id":-100123,"user_id":5}))
        );
    }

    #[tokio::test]
    async fn startup_registers_five_bot_descriptions_even_when_some_calls_fail() {
        const EN: &str = "I'm a join verification bot 🛡️\n\
            When someone joins a group, I ask them to complete a quick human check to keep spam bots out.\n\n\
            If you were blocked from joining by mistake, send me a message explaining what happened and I'll pass it on to the group admins.";
        const JA: &str = "参加認証ボットです 🛡️\n\
            新しいメンバーがグループに参加すると、自動で参加する広告ボットを防ぐため、人間であることを確認する簡単な認証をお願いしています。\n\n\
            誤判定でグループに参加できなくなった場合は、直接メッセージで状況を教えてください。グループの管理者に伝えて対応してもらいます。";
        const RU: &str = "Я бот для проверки при вступлении 🛡️\n\
            Когда в группу вступает новый участник, я прошу его пройти простую проверку, чтобы убедиться, что это реальный человек, и отсеять рекламных ботов, которые автоматически добавляются в группы.\n\n\
            Если вас по ошибке не пускают в группу, напишите мне, что произошло, — я передам сообщение администраторам группы, чтобы они разобрались.";
        const ZH_TW: &str = "我是入群驗證機器人 🛡️\n\
            新成員加入群組時，我會請對方完成一次簡單的真人驗證，擋掉自動加群的廣告機器人。\n\n\
            如果你被誤判而無法加入群組，可以直接傳訊息給我說明，我會轉交給群組管理員處理。";
        const ZH_CN: &str = "我是入群验证机器人 🛡️\n\
            新成员加入群组时，我会请对方完成一次简单的真人验证，挡掉自动加群的广告机器人。\n\n\
            如果你被误判而无法加入群组，可以直接给我发消息说明，我会转交给群组管理员处理。";

        for (group_language, default, chinese) in [("ja", JA, ZH_TW), ("zh-CN", ZH_CN, ZH_CN)] {
            let api = Arc::new(FakeTelegram::default());
            api.push_result("setMyDescription", Err(crate::tg::TgError::new(500, "unavailable")));
            api.push_result("setMyDescription", Ok(json!(false)));
            let bot = Bot::new(api.clone(), 5, "ExampleBot");
            let settings = Settings::from_pairs([
                ("BOT_TOKEN", "example"),
                ("CAP_ADMIN_KEY", "example"),
                ("PUBLIC_BASE_URL", "https://example.test"),
                ("GROUP_LANGUAGE", group_language),
            ])
            .unwrap();

            configure_bot(&bot, &settings).await;

            let bodies: Vec<_> = api
                .calls()
                .into_iter()
                .filter_map(|(method, body)| (method == "setMyDescription").then_some(body))
                .collect();
            assert_eq!(
                bodies,
                [
                    json!({"description": default}),
                    json!({"description": EN, "language_code": "en"}),
                    json!({"description": JA, "language_code": "ja"}),
                    json!({"description": RU, "language_code": "ru"}),
                    json!({"description": chinese, "language_code": "zh"}),
                ]
            );
        }
    }

    #[tokio::test]
    async fn teaching_commands_are_scoped_to_the_review_group_with_one_explicit_pool() {
        for (pools, enabled) in [
            ("-100111,-100112,-100113,-100114", true),
            ("", false),
            ("-100111,-100112;-100113,-100114", false),
        ] {
            let api = Arc::new(FakeTelegram::default());
            let bot = Bot::new(api.clone(), 5, "ExampleBot");
            let settings = Settings::from_pairs([
                ("BOT_TOKEN", "example"),
                ("CAP_ADMIN_KEY", "example"),
                ("PUBLIC_BASE_URL", "https://example.test"),
                ("ADMIN_CHAT_ID", "-100789"),
                ("ALLOWED_CHAT_IDS", "-100111,-100112,-100113,-100114,-100789"),
                ("SHARED_CONFIRMATION_GROUPS", pools),
            ])
            .unwrap();
            assert!(settings.openai_api_key.is_none() && settings.gemini_api_key.is_none());
            configure_bot(&bot, &settings).await;
            let menus: Vec<_> = api
                .calls()
                .into_iter()
                .filter_map(|(method, body)| (method == "setMyCommands").then_some(body))
                .collect();
            assert_eq!(menus.len(), 4);
            let review = json!({"type":"chat","chat_id":-100789});
            assert_eq!(menus.iter().filter(|body| body["scope"] == review).count(), 1);
            for body in menus {
                let commands = body["commands"].as_array().unwrap();
                for command in commands {
                    let name = command["command"].as_str().unwrap();
                    assert!((1..=32).contains(&name.len()));
                    assert!(
                        name.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    );
                    assert!((1..=256).contains(&command["description"].as_str().unwrap().chars().count()));
                }
                for key in [
                    "teachall",
                    "teachall_list",
                    "teachall_remove",
                    "teachall_help",
                    "teachstatus",
                    "teachstatus_list",
                    "teachstatus_remove",
                    "teachstatus_emoji",
                    "blacklist",
                    "teach",
                    "black",
                ] {
                    let expected =
                        enabled && body["scope"] == review && !matches!(key, "blacklist" | "teach" | "black");
                    let count = commands.iter().filter(|item| item["command"] == key).count();
                    assert_eq!(count, usize::from(expected), "{key} with pools {pools:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn admin_scope_registers_sweep_and_keeps_learner_commands() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 5, "ExampleBot");
        let settings = Settings::from_pairs([
            ("BOT_TOKEN", "example"),
            ("CAP_ADMIN_KEY", "example"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("ADMIN_CHAT_ID", "-100789"),
            ("OPENAI_API_KEY", "test-only"),
            ("LEARNER_MODE", "on"),
        ])
        .unwrap();
        configure_bot(&bot, &settings).await;
        let calls = api.calls();
        assert_eq!(calls[0].0, "setMyCommands");
        assert_eq!(calls[0].1["scope"], json!({"type":"all_group_chats"}));
        assert_eq!(
            calls[0].1["commands"],
            json!([
                {"command":"kick","description":texts::COMMAND_KICK},
                {"command":"unban","description":texts::COMMAND_UNBAN},
                {"command":"help","description":texts::COMMAND_HELP_GROUP},
            ])
        );
        assert_eq!(calls[1].0, "setMyCommands");
        assert_eq!(calls[1].1["scope"], json!({"type":"all_private_chats"}));
        assert_eq!(
            calls[1].1["commands"],
            json!([{"command":"help","description":texts::COMMAND_HELP_PRIVATE}])
        );
        assert_eq!(
            calls[2],
            ("setMySettings".into(), json!({"supports_join_request_queries":true}))
        );
        assert_eq!(calls[3].0, "setMyCommands");
        let scoped = &calls[3].1;
        assert_eq!(scoped["scope"], json!({"type":"chat","chat_id":-100789}));
        let names: Vec<_> = scoped["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|command| command["command"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "kick",
                "unban",
                "help",
                "raid",
                "raid_status",
                "raid_on",
                "raid_off",
                "digest",
                "learned",
                "sweep",
                "sweepstatus"
            ]
        );
    }

    #[tokio::test]
    async fn learner_menu_respects_the_group_allowlist_but_does_not_require_a_listed_dm() {
        for (chat_id, expected) in [("-100789", false), ("-100123", true), ("123", true)] {
            let api = Arc::new(FakeTelegram::default());
            let bot = Bot::new(api.clone(), 5, "ExampleBot");
            let settings = Settings::from_pairs([
                ("BOT_TOKEN", "example"),
                ("CAP_ADMIN_KEY", "example"),
                ("PUBLIC_BASE_URL", "https://example.test"),
                ("ADMIN_CHAT_ID", chat_id),
                ("ALLOWED_CHAT_IDS", "-100123"),
                ("LEARNER_MODE", "on"),
            ])
            .unwrap();
            configure_bot(&bot, &settings).await;
            let (_, menu) = api
                .calls()
                .into_iter()
                .find(|(method, body)| method == "setMyCommands" && body["scope"]["type"] == "chat")
                .unwrap();
            let commands = menu["commands"].as_array().unwrap();
            for key in ["digest", "learned"] {
                assert_eq!(
                    commands.iter().any(|item| item["command"] == key),
                    expected,
                    "{key} in {chat_id}"
                );
            }
            assert!(commands.iter().any(|item| item["command"] == "sweep"));
        }
    }

    #[tokio::test]
    async fn admin_scope_registers_sweep_without_learner_after_settings_failure() {
        let api = Arc::new(FakeTelegram::default());
        api.push_result(
            "setMySettings",
            Err(crate::tg::TgError::new(500, "settings unavailable")),
        );
        let bot = Bot::new(api.clone(), 5, "ExampleBot");
        let settings = Settings::from_pairs([
            ("BOT_TOKEN", "example"),
            ("CAP_ADMIN_KEY", "example"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("ADMIN_CHAT_ID", "123"),
            ("LEARNER_MODE", "off"),
        ])
        .unwrap();
        configure_bot(&bot, &settings).await;
        let calls = api.calls();
        assert_eq!(calls.len(), 10);
        assert_eq!(calls[3].0, "setMyCommands");
        let scoped = &calls[3].1;
        assert_eq!(scoped["scope"], json!({"type":"chat","chat_id":123}));
        let names: Vec<_> = scoped["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|command| command["command"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["help", "sweep", "sweepstatus"]);
    }

    #[tokio::test]
    async fn admin_scope_registration_failure_allows_bot_setup_to_continue() {
        let api = Arc::new(FakeTelegram::default());
        api.push_result("setMyCommands", Ok(json!(true)));
        api.push_result("setMyCommands", Ok(json!(true)));
        api.push_result(
            "setMyCommands",
            Err(crate::tg::TgError::new(403, "private response body")),
        );
        let bot = Bot::new(api.clone(), 5, "ExampleBot");
        let settings = Settings::from_pairs([
            ("BOT_TOKEN", "example"),
            ("CAP_ADMIN_KEY", "example"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("ADMIN_CHAT_ID", "123"),
            ("ALLOWED_CHAT_IDS", "-100123"),
            ("OPENAI_API_KEY", "test-only"),
            ("LEARNER_MODE", "on"),
        ])
        .unwrap();
        configure_bot(&bot, &settings).await;
        let calls = api.calls();
        assert_eq!(
            calls.iter().map(|(method, _)| method.as_str()).collect::<Vec<_>>(),
            [
                "setMyCommands",
                "setMyCommands",
                "setMySettings",
                "setMyCommands",
                "setMyCommands",
                "getChatMember",
                "setMyDescription",
                "setMyDescription",
                "setMyDescription",
                "setMyDescription",
                "setMyDescription",
            ]
        );
    }
}
