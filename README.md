<h1 align="center">zeta-gate</h1>

<p align="center">A Telegram join gate with self-hosted Cap proof of work and post-join spam analysis, in one small Rust binary.</p>

<p align="center"><b>English</b> · <a href="README.zh-TW.md">正體中文</a></p>

zeta-gate protects Telegram supergroups before and after a member's first post. New members normally stay muted until they pass a self-hosted [Cap](https://github.com/tiagozip/cap) check in a Telegram Mini App. The bot then checks their messages and edits for spam. Depending on the evidence and your settings, it can send a case to moderators, delete a message and mute the sender, or ban the account.

> [!NOTE]
> Group notices and verification pages support Traditional and Simplified Chinese, English, Japanese and Russian. Admin controls use Traditional Chinese. The optional decision AI prompt is tuned for a Chinese-language community about AI tools and APIs.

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
- **Learning from moderator decisions.** The bot can learn from past decisions and propose rules that send matching messages to moderators. In `confirmed` or `enforce` mode, active [learned join rules](docs/moderation.md#learned-join-rules) can automatically ban eligible direct joiners. Each group can also use its last 30 days of retained rejections to recognise recurring [display name patterns](docs/pattern-learner.md#learned-name-patterns), which can permanently ban an eligible direct joiner. One matching legitimate member or moderator clearance vetoes a name pattern. Use `/learned feedback` in the review chat to check the counts.
- **Optional decision AI.** Much like [Jev](https://typesafe.ai/blog/introducing-system-one-models-and-jev), zeta-gate can assess borderline messages by asking fixed questions. Is this post selling something? Does it ask readers to make contact elsewhere? The [OpenAI Decisions API](https://developers.openai.com/api/docs/guides/decisions) or [Gemini Decision 2](https://aistudio.google.com/docs/models/gemini-decision-2) answers, and the other can serve as backup. Probabilities and intent categories come back directly, with no text reply generated. Gemini can also assess media if enabled separately. A score alone cannot ban anyone. Local name matching needs no AI key.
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

1. When someone joins directly, the bot normally mutes them and posts a verification prompt. If a [learned join rule](docs/moderation.md#learned-join-rules) or qualifying name pattern matches, the bot can ban the account and notify moderators. This usually happens before the prompt is posted, but a prompt may appear first if Telegram's service message arrives early.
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
2. List your source group IDs in `ALLOWED_CHAT_IDS`. An empty list serves every group the bot joins.
3. Set `ADMIN_CHAT_ID` to a private admin group for review cards and include its ID in `ALLOWED_CHAT_IDS`. The default `MODERATION_MODE=confirmed` applies only the [ban tier](docs/moderation.md#tiers); use `shadow` to start without automatic actions.

The binary reads only process environment variables and does not load `.env` itself. Every setting is listed in [`.env.example`](.env.example).

> [!IMPORTANT]
> Learning is off by default. If you enable it, check the [learner settings](docs/configuration.md#pattern-learner) before accepting new members. With `JOIN_RULES=auto` in `confirmed` or `enforce` mode, previous moderator decisions may already be enough to ban the next matching direct joiner permanently. Set `JOIN_RULES=shadow` to stop learned join rules and name patterns from banning anyone. Other protections may still ban under their own settings.

## Commands

Set `ADMIN_CHAT_ID` to a private review group. If `ALLOWED_CHAT_IDS` is nonempty, include the review group
alongside authorized source groups. The bot leaves unlisted groups on membership updates. Listed review
groups also receive ordinary verification and moderation. Keep the review group out of the shared pool.

After a successful `/kick` ban, the bot tries to delete up to 200 indexed messages from the target in
the source group over the last 48 hours, plus the original post if you replied to it. The sweep card's
**Kick** button only removes a member for 60 seconds.

Telegram's slash menu depends on the chat, your role and the enabled features. You can still type the
commands below with spaces. Square brackets mark optional arguments. Menu shortcuts use the same
permissions and arguments as the corresponding commands.

- Group admins can select `/raid_status`, `/raid_on` or `/raid_off`. In the review group, add the source
  group ID when switching modes, for example `/raid_on -100111`.
- With shared teaching configured, the review group menu includes `/teachall_list`, `/teachall_remove`,
  `/teachall_help`, `/teachstatus_list`, `/teachstatus_remove` and `/teachstatus_emoji`. Only the current
  review group owner can use them.

### Private review group

“Owner” means the current review group owner. Send [cross-group bans](docs/moderation.md#permanent-bans-from-the-review-group) from your own account as new messages. Both you and the bot need ban rights in the source group.

| Task | Command | Who | Effect and limits |
|---|---|---|---|
| Ban by user ID | `/kick 42` | Owner | **Immediate permanent ban** if exactly one group qualifies. Groups where you or the bot lack ban rights are excluded. Unresolved checks or multiple matches stop the ban. |
| Specify a source | `/kick -100111 42` | Owner | Permanently bans only in the named group. Keep the minus sign on the group ID. |
| Reply to a single-member ad card | `/kick` | Owner | Permanently bans the member on the original pending or muted case card. |
| Reply to a sweep or nomination | `/kick 1 2` or `/kick A1 A3` | Owner who started the batch | Permanently bans only the listed rows on the original card, regardless of checkmarks. |
| Lift a ban | `/unban -100111 42` | Owner | Unbans one user in a managed group where the bot has ban rights, even if the owner is not a source admin. |
| [Review members](docs/pattern-learner.md#member-sweep) | `/sweep` or `/sweep <group>` | Source admin with ban rights | Pick a group or filter by name. An ID, public handle or supported link starts a full scan of observed members. No automatic action. |
| Check a card | `/sweepstatus <number>` | Initiator with current access | Shows saved results. On the original card, Kick removes for 60 seconds and Ban is permanent. |
| List active raids | `/raid status` | Named review admin | Lists active raids in managed groups. |
| Control a raid | `/raid on -100111`, `/raid off -100111` | Named review admin | Requires an allowed supergroup where the bot is an admin. Manual mode stays on until stopped. |
| **Teach and blacklist** | Reply with `/teachall` or send `/teachall <text or URL>` | Owner | Adds a teaching example and a local blacklist entry together. |
| Manage samples | `/teachall list [page] [keyword]`, `/teachall remove <combined-id>` | Owner | Search without adding or scoring. Open **私訊查看** in your private chat. Removal deletes the whole sample and its saved original. |
| Teach an emoji status | `/teachstatus 42`, `/teachstatus emoji <id>` | Owner | Uses the user's current status or a specific emoji. Manage with `/teachstatus list [page]` and `/teachstatus remove <id>`. |
| Run the learner | `/digest` | Review admin | Generates a digest and proposals when the learner is enabled. |
| Manage rules | `/learned` | Review admin | Lists learned rules and controls. Optional [avatar style counts](docs/pattern-learner.md#avatar-style) cover groups you also administer. |
| [Local feedback](docs/pattern-learner.md#local-feedback) | `/learned feedback [page]` | Admin in both review and source groups | Shows one group's 30-day weights, [name pattern statistics](docs/pattern-learner.md#learned-name-patterns), review rules and Gemini example counts. Defaults to page 1. |
| Show help | `/help` | Group members | Shows the management guide for the current configuration. |

`/teachall list`, keyword searches, `/teachstatus list` and `/learned` send all results automatically,
split across messages as needed. Specify a page on either teaching list to receive just that page.

When a sweep finds candidates, the bot also tries to send a searchable, read-only `sweep.html`.
Open it locally in a browser and use the original Telegram cards for decisions. **Do not forward the file.**

Use `/teachall https://example.org/offer` to blacklist that URL. You can also submit a single handle or
invite link. Paste a whole ad to match the full text and keep its links tied to that example.
If a newly submitted or resubmitted ad contains a clear offer but no links or handles, an exact match
on a member's entire bio triggers **review only**.

Try `/teachall list example.org`. Successfully added manual and automatic samples can contain sensitive
text, URLs, bios or captions. The bot keeps these locally after the command disappears, without the
attachment itself. Only the current review owner can open the original in private. Older fingerprints
may require the full text, URL or handle.

[Shared teaching](docs/moderation.md#manual-examples) requires exactly one explicit `SHARED_CONFIRMATION_GROUPS` pool of at least two allowed source groups, excluding the review group. Local blacklist matching works without a decision API. With Gemini assessment enabled, the bot sends selected teaching material to Google.

Example without a decision API. The first ID is the review group and the other two are source groups.

```dotenv
ADMIN_CHAT_ID=-1001234567890
ALLOWED_CHAT_IDS=-1001234567890,-1001234567891,-1002345678901
SHARED_CONFIRMATION_GROUPS=-1001234567891,-1002345678901
LLM_MODE=off
```

### Groups managed by the bot

| Task | Command | Who | Effect and limits |
|---|---|---|---|
| Ban a member | Reply to the member’s message with `/kick`, or use `/kick 42`, `/kick @example_seller` or `/kick t.me/example_seller` | Admin with ban rights | Permanently bans a verified target. Replies work on the member's own messages from before the bot joined. Known usernames are rechecked. |
| [Identify an unknown account](docs/moderation.md#identifying-a-member-with-kick-in-the-source-group) | `/kick @example_seller` | Named admin with ban rights | Open the private picker within five minutes. The bot checks membership and username. Confirm the group and account to ban permanently. |
| Ban a posting channel | Reply to a channel post with `/kick` or use `/kick <negative-channel-id>` | Admin with ban rights | Blocks the channel from posting in this group. |
| Community moderation | Reply to the member’s message with `/kick` or `/kick 42` | Established members | Confirm to ban permanently, subject to cooldown. Default tenure limits are 30 days or more for the caller and under 30 days for the target. Both are configurable. |
| Unban a member | `/unban` or `/unban <ID, @username or name>` | Local admin with ban rights or the review owner using their own account | No argument opens the recent-ban picker. A unique name or username match can unban immediately. The bot needs ban rights. |
| Unban a channel | `/unban <negative-channel-id>` | Local admin with ban rights only | Allows the channel to post again. |
| Check or control a raid | `/raid status`, `/raid on`, `/raid off` | Named admin with ban rights | Applies to this supergroup only. Manual mode requires an explicit stop. |
| Show help | `/help` | Group members | Shows instructions in the group's language. |

Use `/start` only in a private chat with the bot for help or to follow a verification or picker link.

## Documentation

[Changelog](CHANGELOG.md) · [正體中文更新紀錄](CHANGELOG.zh-TW.md)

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
