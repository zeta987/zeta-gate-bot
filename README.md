<h1 align="center">zeta-gate</h1>

<p align="center">A Telegram join gate with self-hosted Cap proof of work and post-join spam analysis, in one small Rust binary.</p>

<p align="center"><b>English</b> · <a href="README.zh-TW.md">正體中文</a></p>

zeta-gate protects Telegram supergroups from ad accounts in two layers. New members stay muted until they pass a self-hosted [Cap](https://github.com/tiagozip/cap) check inside a Telegram Mini App. After that, a rule engine scores every message and edit, learns each group's spam campaigns from admin decisions, and can ban, delete and mute, or ask admins to review.

> [!NOTE]
> Bot messages and pages are in Traditional Chinese (zh-TW). The optional decision AI prompt is tuned for a Chinese-language community about AI tools and APIs.

## Why

A CAPTCHA alone stops only the cheapest bots. zeta-gate adds:

- **Session-bound Cap traffic.** The browser reaches capd only through the bot's same-origin proxy, and every challenge and token belongs to one verification session, so tokens solved elsewhere are rejected.
- **Signed identity.** The Mini App's Telegram `initData` is verified, so a forged or borrowed launch cannot verify someone else.
- **Risk markers.** capd markers for CDP, stealth patches, AI agents and untrusted input fail the session. One IP verifying many accounts goes to admin review.
- **Watching after the door.** Headed browsers driven like a human, and people paid to join, can still pass any CAPTCHA. Accounts may also wait, or edit a link into a harmless post later. The second layer checks what members post after joining, edits included.

| Red-team attempt | Result |
|---|---|
| Playwright, Puppeteer, Selenium; any headless mode | Blocked at the CAPTCHA |
| Chromedriver-based stealth tools | Fail on risk markers |
| Script clicks from an extension or WebView; programmatic `solve()` | Fail on behaviour markers |
| Headed, CDP-patched drivers with real mouse input; OS-level input automation | **Can still pass** |

## Features

- **Join gate**: mute on arrival, Mini App verification, join-request support, and a 24-hour probation by default. Verification failures and timeouts normally lead to escalating temporary bans. A second qualifying unstarted timeout in the same group within seven days results in a permanent ban. An admin can also remove a member permanently from the in-group prompt. `/unban` lifts either permanent ban.
- **Spam analysis**: ad lexicon, promoted handles and links, a per-group campaign registry, message fingerprints, edit tracking and sender tenure. Text is normalised first to defeat look-alike and invisible-character tricks.
- **Moderation modes**: `off`, `shadow`, `confirmed` (default) and `enforce`, with review cards and one-tap undo in a private admin chat.
- **Community tools** include `/kick` for admins and long-standing members, `/unban` with a picker, and `/sweep` member checks for moderators. The [review group owner](docs/moderation.md#permanent-bans-from-the-review-group) can use `/kick 42` for a permanent ban when all group checks succeed and exactly one source group qualifies.
- **Optional AI**: a decision AI (OpenAI or Gemini Decisions) for borderline newcomer messages, and a pattern learner that proposes rules from confirmed ads. Both are off by default, and neither bans anyone by itself.
- **Attack lab**: `zeta-gate-lab` runs the real gate against a fake Telegram for local security testing.
- **Small footprint**: a prototype measured about 7 MiB resident idle and about 20 MiB under load.

## How it works

```mermaid
flowchart LR
    TG["Telegram Bot API"]
    BOT["zeta-gate: poller, web server, SQLite"]
    BR["Member browser: Telegram Mini App"]
    CAP["capd: Cap server"]
    VK[("Valkey")]
    BOT -->|"long polling over HTTPS"| TG
    BR -->|"HTTPS via reverse proxy or Cloudflare"| BOT
    BOT -->|"private network"| CAP
    CAP --> VK
```

One process long-polls Telegram, serves the Mini App and its API, and keeps all state in one SQLite file. The browser only talks to the bot. Cap's widget files, challenges and redeems pass through the bot's proxy to capd, which stays on the private network with Valkey.

1. A member joins. The bot mutes them and posts a verification prompt in the group.
2. The member opens the Mini App from a private chat with the bot.
3. The bot checks the signed `initData`, then has capd verify the solved Cap token and report risk markers.
4. The bot passes the member, fails them, or sends the case to admin review.

## Quick start

You need Docker Compose 2.24 or newer, a public HTTPS origin for the bot (a reverse proxy or a tunnel), and a bot token from BotFather.

```bash
git clone https://github.com/zeta987/zeta-gate-bot.git
cd zeta-gate-bot
cp .env.example .env
# Fill in BOT_TOKEN, PUBLIC_BASE_URL, CAP_ADMIN_KEY (e.g. openssl rand -hex 24) and ALLOWED_CHAT_IDS
docker compose up -d --build
curl http://127.0.0.1:8080/healthz
# {"cap":true,"edge":"direct","ok":true}
```

This starts the bot, capd and Valkey. The bot listens on `127.0.0.1:8080`; point the proxy or tunnel for `PUBLIC_BASE_URL` at it. Then:

1. Add the bot to a **supergroup** as an admin that can ban users, delete messages and add members.
2. Set `ALLOWED_CHAT_IDS` to your group id. An empty list serves every group the bot joins.
3. Set `ADMIN_CHAT_ID` to a private admin group for review cards. The default `MODERATION_MODE=confirmed` applies only the [ban tier](docs/moderation.md#tiers); use `shadow` to start without automatic actions.

The binary reads only process environment variables and does not load `.env` itself. Every setting is listed in [`.env.example`](.env.example).

## Documentation

| Topic | English | 正體中文 |
|---|---|---|
| Overview: full feature list, verification flow, source layout | [overview](docs/overview.md) | [概覽](docs/zh-TW/overview.md) |
| Deployment: Docker, Dokploy, reverse proxy, client IPs | [deployment](docs/deployment.md) | [部署方式](docs/zh-TW/deployment.md) |
| Configuration: all environment variables | [configuration](docs/configuration.md) | [設定說明](docs/zh-TW/configuration.md) |
| Moderation: scoring, tiers, cards, learning | [moderation](docs/moderation.md) | [內容審核](docs/zh-TW/moderation.md) |
| Decision AI | [decision-ai](docs/decision-ai.md) | [決策 AI](docs/zh-TW/decision-ai.md) |
| Pattern learner and member sweep | [pattern-learner](docs/pattern-learner.md) | [廣告模式學習](docs/zh-TW/pattern-learner.md) |
| Attack lab | [security-lab](docs/security-lab.md) | [安全性測試](docs/zh-TW/security-lab.md) |
| Stored data and retention | [privacy](docs/privacy.md) | [資料與隱私](docs/zh-TW/privacy.md) |

## Development

The toolchain is pinned to Rust 1.99.1 (edition 2024) in `rust-toolchain.toml`.

```bash
cargo fmt --check
cargo clippy --all-targets --features lab
cargo test --features lab                                           # full suite
cargo test --test spam_gate --test moderation_gate -- --nocapture   # spam corpus gates
```

Several integration tests compile only with the `lab` feature, so plain `cargo test` skips them.

## License and credits

zeta-gate is released under the [MIT License](LICENSE).

- [Cap](https://github.com/tiagozip/cap) by tiagozip (Apache-2.0) provides the proof of work and browser checks. It runs as a separate service and is not bundled.
- `data/TSCharacters.txt` comes from [OpenCC](https://github.com/BYVoid/OpenCC) (Apache-2.0); see `data/OPENCC-NOTICE`.
- `src/spam/public_suffix_list.dat` is the [Public Suffix List](https://publicsuffix.org) (MPL-2.0).
- The community `/kick` rules are inspired by [z-mio/judgment-bot](https://github.com/z-mio/judgment-bot) (MIT).
