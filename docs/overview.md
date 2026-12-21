# Overview

English · [正體中文](zh-TW/overview.md) · [README](../README.md)

## Features

**Join gate**

- The bot mutes members who enter the ordinary direct-join gate. The group gets a prompt with a button that opens the bot in a private chat, and the bot replies with the verification Mini App.
- Active [learned join rules](moderation.md#learned-join-rules) can permanently ban a matching direct joiner before the prompt in Enforce or Confirmed groups with a separate admin chat. A stable 10% holdout per group and account goes through verification.
- Self-hosted Cap: HashWX proof of work, browser instrumentation, automated-browser blocking and behaviour analysis. The bot configures capd and its own site key at startup, so the Cap dashboard needs no manual steps.
- Join requests work too: in the classic flow the bot messages the requester; in the guard-bot flow the Mini App opens inside the join request itself.
- After passing, the member is on probation for 24 hours by default (text and photos only), then gets full rights. The usual removal after a failure or timeout has a cooldown that grows with repeated failures within 24 hours (1 minute, 10 minutes, 1 hour, 1 day). Anything the member posted while verification was pending is deleted.
- An unstarted timeout counts as a strike when the direct-join prompt arrives within five seconds, verification stays healthy throughout the window, and the group stays out of raid mode. Opening the bot conversation or the verification page before the deadline keeps a timeout on the usual cooldown. A second strike for the same member in the same group within seven days results in a permanent ban. Passing verification, an admin releasing a pending member through Telegram, or a successful `/unban` clears the member's strikes in that group.
- [Raid mode](#raid-mode) pauses verification prompts for direct joins when a group meets its raid thresholds.
- Admin review instead of a hard fail for configurable risk markers, for the per-IP farm rule, for accounts whose profile shows a destination already confirmed as spam, and when a real person cannot get through and asks for help.
- Admins with the right to ban users can release or remove pending members with buttons on the prompt. Removing a member from the in-group verification prompt bans them permanently until an admin lifts the ban with `/unban`. After a declined join request, repeat requests still follow the cooldown ladder. Join and leave service messages are deleted (configurable).

**Post-join spam analysis**

- Every message and edit in a served supergroup is scored: ad lexicon, promoted destinations (handles, `t.me` links, URLs, text links, inline buttons, forward origins), the group's campaign registry, message fingerprints, edits that add content, and sender tenure.
- Text is normalised before matching (NFKC, invisible characters removed, Cyrillic and Greek look-alikes mapped to Latin, Traditional Chinese folded to Simplified), which defeats common evasion tricks.
- Four modes, from `off` through observe-only `shadow` to fully automatic `enforce`.
- Review cards in an admin chat with one-tap confirm, release, delete or mute, and an undo button on automatic bans.
- Learns per group, and only admins can confirm. Warnings about ads and quoted ad reports are treated differently from ads.

**Community `/kick` and admin `/unban`**

- In the source group, an admin with ban rights can use `/kick` to ban immediately. By default, members with at least 30 days in the group can permanently ban accounts that joined less than 30 days ago, after a confirmation and with a cooldown based on their own tenure (1 minute at 90 days or more, 30 minutes at 60 or more, 1 hour at 30 or more or when unknown). Both tenure limits are configurable. The bot tries to delete the target's messages from the last 48 hours.
- In the [private review group](moderation.md#permanent-bans-from-the-review-group), the owner can send `/kick 42` to permanently ban a member if all checks succeed and exactly one source group qualifies. To choose the group explicitly, send `/kick -100111 42` or reply to an original sweep, nomination or single-member ad review card. The owner needs ban rights in the source group.
- In the source group, admins with ban rights can use `/unban` to open the recent-ban picker or specify an `@username`, ID or name.
- The review group owner can send `/unban <negative-group-ID> <positive-user-ID>`, for example `/unban -100111 42`, in a private chat with the bot, the review group or any group where the bot receives the command. Send a new message from your own account. Anonymous, forwarded and edited messages do not qualify. A group message exposes both IDs to other readers.
- Each time, the bot checks Telegram for the sole current human `creator` of the group configured in `ADMIN_CHAT_ID`. No separate owner ID is needed. Other review group admins gain no extra rights, and failed checks grant none. The target must be a different managed group where the bot is an administrator with permission to restrict members. This exception covers [individual unbans](moderation.md#admin-cards) only.
- After an unban, the bot tries to notify the user privately and includes a rejoin button when a link is available.

**[Manual examples](moderation.md#manual-examples)** — The private review group owner can use `/teachall` to save both a teaching example and a local blacklist entry. Local matching works without a decision API. A standalone URL, handle or invite link is a destination. Links inside submitted copy are not separately blacklisted. Use `/teachall list [page] [keyword]` to find a sample and `/teachall remove <combined-id>` to withdraw it in full. Only the current owner can open saved originals with **私訊查看** in private, even after the command is deleted. Search covers text, URLs, bios and captions without submitting anything for assessment. Older fingerprints may require an exact match. Use `/teachstatus` to flag a specific emoji status for [join review or an additional bio check](moderation.md#emoji-statuses).

**Optional decision AI**

- OpenAI or Gemini can review borderline newcomer posts. Gemini can also assess full bios and attachments in groups you enable. A model verdict alone cannot ban a member. See [Decision AI](decision-ai.md) for controls and evidence requirements.

**Attack lab**

- A local-only binary, `zeta-gate-lab`, runs the real gate against a fake Telegram, so you can aim browsers and automation tools at the verification page and read the verdict.

## Delayed message deletion

Telegram's [deleteMessages](https://core.telegram.org/bots/api#deletemessages) accepts up to 100 messages
from one chat per request. Telegram sets no display duration for notices. The bot first tries to delete
ordinary verification results after 20 seconds. Other temporary messages keep their own schedules.

On HTTP 429, the bot pauses delayed deletions in that chat alone for the full positive
[`retry_after`](https://core.telegram.org/bots/api#responseparameters) interval. Without a positive value,
or for transient network or server errors, it waits 1, 2 and 4 seconds between attempts. Each batch gets
up to three retries within 10 minutes of its scheduled deletion. If the wait would exceed that window,
the bot stops instead of retrying early. Permanent errors end retries. Pending jobs are lost on restart.

## Raid mode

Raid mode starts independently in each group. By default, any of these triggers can start it:

- 10 distinct gated direct joiners in 60 seconds.
- 15 distinct gated direct joiners in five minutes, with at least 10 resolved direct sessions and at most 20% of them passed. The gate checks this trigger on joins—and during sweeps only after a new rejection or timeout, never after a pass—counting outcomes resolved in the last `300 + VERIFY_TIMEOUT` seconds. Sweeps never evaluate the 60-second trigger.
- A Telegram 429 on a verification prompt, with at least five distinct gated direct joiners in the last 60 seconds. Rate-limited gate prompts are sent only once.

Resolved outcomes include passes, explicit rejections and timeouts. The prompt must have arrived within five seconds of the join. For a timeout to count, Cap must also have stayed healthy throughout the verification window. Pending sessions, infrastructure failures, cancellations and raid removals are excluded. Join requests and joins exempt from direct verification are outside these windows.

The joiner who crossed the threshold and later gated joiners are subject to a 60-second Telegram ban with no individual prompt. An eligible learned rule can impose a permanent ban first. The bot suspends the rule when its raid bans reach the per-rule ceiling. During raids it reports these bans in the end summary. The gate also removes any in-flight direct joiners who have yet to start verification and deletes their prompts. Members who opened the bot conversation or verification page can still finish. Raid removals add neither a failure nor a strike. While the raid is active, the group receives no individual verification-timeout notices. Any overlap with a raid disqualifies a timeout from counting as a strike, even after the raid ends.

If Telegram refuses a raid removal, the gate keeps the joiner muted while the sweep retries. After the raid ends, opening the bot conversation or verification page clears the raid-pending state so the session continues normally and a later pass or explicit rejection counts like any other resolved outcome. If the raid-pending session instead ends by timeout (including a pre-raid prompted session), the gate applies a 60-second removal with neither a failure nor a strike, and leaving before removal adds no failure either. The group receives a public verification-timeout notice only if that removal succeeds; if Telegram still refuses it, the gate stays quiet in the group, lifts the mute through the permission-action retry queue (restoring saved permissions or keeping any active moderation mute), and sends one notice to the configured admin chat.

If Telegram cannot confirm a permanent join-rule ban, the pending-ban sweep handles the joiner. A direct join
event that still has a pending ban gets a verification mute if needed and creates no verification or raid-removal
session. The sweep can make one follow-up ban request that may take effect. A 429 defers it until the retry is due.
If the sweep stops trying to ban a member who is still muted, an admin must decide whether to unmute or remove them.

A single bilingual notice stays in the group for the raid. If sending it fails, the next eligible sweep makes one more attempt after Telegram's `retry_after` delay, if given. The bot deletes the notice when the raid ends.

Admins with the right to ban members can run `/raid status`, `/raid on` or `/raid off` in the group. In the configured admin chat, admins using their own accounts can list all active raids with `/raid status` or target a group with `/raid on <group-id>` and `/raid off <group-id>`. The target must be an allowed supergroup where the bot is an admin.

The default automatic raid ends after at least 10 minutes once fewer than five different accounts made gated joins in the group in the last five minutes. An account that leaves and rejoins counts once. `/raid on` starts a manual raid or converts an active automatic raid to manual mode. A manual raid stays active until an admin runs `/raid off`. The [thresholds and minimum duration](configuration.md#raid-mode) are configurable. Active raids survive a restart, and the rolling join and outcome windows begin accumulating again. The admin chat receives a start card with the trigger and an end card with the duration and counts of joins, silent removals and learned-rule bans. An open manual raid with rule bans also sends an interim card after 24 hours and every 24 hours thereafter. The interim and end cards provide bulk unban for that raid.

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

One process long-polls Telegram, serves the Mini App and the verification API, and keeps its state in one SQLite file. The browser only ever talks to the bot: Cap's widget files, challenges and redeems go through the bot's same-origin proxy, which forwards them to capd on the private network together with the client IP. capd and Valkey are never exposed to the internet.

An ordinary direct join that reaches the verification gate goes like this:

1. A member joins. The bot mutes them, opens a verification session and posts the prompt in the group. Anything they post before passing is deleted.
2. The member taps the button. In the private chat the bot checks that the link belongs to them, runs the account scan, and replies with the Mini App button.
3. The page sends Telegram's signed `initData` to the bot, which verifies it and returns a short-lived page token.
4. The Cap widget solves its challenge through the proxy. The bot has capd verify the token and reads the risk markers.
5. The bot passes, fails or sends the case to admin review. Permission changes that Telegram refuses are queued in SQLite and retried after 30 s, 2 min, 10 min and 30 min; if all of them fail, admins are asked to lift the mute by hand.

The bot also treats the join service message as a join signal, so a join is still gated when Telegram's join update is lost, for example during an API outage. Whichever of the two arrives first starts the gate, and the member is gated once. The service message alone does not gate a member the bot saw in the group before the join with no recorded join, a member added by an admin, or a member whose join request the bot handled.

Only a human admin with the right to restrict members releases a pending member by lifting the mute in Telegram. When another admin bot, an anonymous admin or an account without that right lifts it, the bot mutes the member again and verification continues; admins can still release the member with the button on the prompt. Promoting a pending member to administrator still ends verification.

## Development

The toolchain is pinned to Rust 1.99.1 in `rust-toolchain.toml` (edition 2024), with `rustfmt`, `clippy` and `llvm-tools-preview`.

```bash
cargo fmt --check
cargo clippy --all-targets --features lab
cargo test --features lab                                     # full suite
cargo test --test spam_gate --test moderation_gate -- --nocapture   # corpus gates with tier tables
cargo llvm-cov --features lab                                 # coverage, needs cargo-llvm-cov
```

The suite has 29 integration test files under `tests/` plus unit tests. Eight of those files (`bot_handlers`, `gate_account`, `gate_p2`, `lab_smoke`, `moderation_bot`, `moderation_observer`, `tg_poll`, `web_flow`) compile only with the `lab` feature, so plain `cargo test` skips them.

| Path | Contents |
|---|---|
| `src/gate/` | Verification: capd client, `initData` checks, verdict policy, permissions, account scan |
| `src/web/` | axum server, Mini App, API, Cap proxy, rate limits |
| `src/bot/` | Telegram handlers, commands, cards; all zh-TW texts are in `src/bot/texts.rs` |
| `src/spam/` | Normalisation, lexicon, destinations, fingerprints, scoring |
| `src/moderation/` | Tiers, modes and actions |
| `src/judge/` | Decision AI providers, guards, prompt |
| `src/tg/` | Bot API client and update parsing |
| `src/db/` | SQLite schema, migrations and queries |
| `src/bin/zeta-gate-lab.rs`, `lab/` | Attack lab and the control-experiment kit |

## Resource use

A prototype of this design (glibc, single-threaded Tokio runtime) measured about 7 MiB resident idle and roughly 20 MiB (17 to 21 MiB) under load. The release binary has not been measured again yet. The runtime uses Tokio's `current_thread` scheduler with at most 4 blocking threads and, on glibc Linux, returns freed memory to the system with `malloc_trim` every 5 minutes. The image sets `MALLOC_ARENA_MAX=2`, which measured better than mimalloc for this workload. capd and Valkey run as separate services and are not included in these figures.
