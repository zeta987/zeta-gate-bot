# Configuration

English · [正體中文](zh-TW/configuration.md) · [README](../README.md)

Settings are environment variables. Parsing rules:

- Required variables must be non-empty.
- **Strict booleans** (`RISK_FAIL_DEFAULTS`, `CAP_DETECT_AUTOMATED_INTERACTIONS`, `ACCOUNT_SCAN`, `PROBATION_ALLOW_PHOTOS`) accept `1`/`true`/`yes`/`on` or `0`/`false`/`no`/`off` in any case. Anything else, an empty value included, stops startup.
- Other booleans read `1`/`true`/`yes`/`on` as true and any other text as false; an empty value means the default.
- An empty integer means the default.
- Text settings with a default (`CAP_INTERNAL_URL`, `CAP_SITE_KEY_NAME`, `CAP_BLOCK_AGENTS`, `CAP_BEHAVIOR`, `DB_PATH`, `WEB_HOST`, `LOG_LEVEL`) keep an empty value as empty; the default applies only when the variable is unset. Delete the line instead of writing `KEY=`.
- Mode values are exact lowercase labels; `LOG_LEVEL` is uppercase.

## Required

| Name | Default | Meaning |
|---|---|---|
| `BOT_TOKEN` | | Bot API token from BotFather. |
| `PUBLIC_BASE_URL` | | Public HTTPS origin of the bot, e.g. `https://gate.example.com`. Used for the Mini App URL and as capd's CORS origin. A trailing `/` is removed. |
| `CAP_ADMIN_KEY` | | capd's admin key (also the dashboard password). The bot uses it to manage its site key. Use a long random value. |

## Groups and verification

| Name | Default | Meaning |
|---|---|---|
| `ALLOWED_CHAT_IDS` | empty | Comma-separated chat ids to serve, e.g. `-1001234567890`. Empty serves every group the bot is added to. In a group that is not on a non-empty list, the bot posts a notice and leaves. |
| `VERIFY_TIMEOUT` | `300` | Seconds a newcomer has to finish verification. |
| `REVIEW_TIMEOUT` | `1800` | Seconds admins get when a direct join is sent to review automatically. A review the member asked for keeps the original deadline. |
| `INITDATA_MAX_AGE` | `600` | Maximum age in seconds of the Mini App `initData` signature. |
| `PROBATION_SECONDS` | `86400` | After passing, the member can send only text (and photos, see below) for this long. `0` gives full rights at once; otherwise 30 to 31622400 (366 days), because Telegram treats restrictions outside that window as permanent. |
| `PROBATION_ALLOW_PHOTOS` | `true` | Strict boolean. Allow photos during probation. |
| `DELETE_SERVICE_MESSAGES` | `true` | Delete join and leave service messages. |
| `ACCOUNT_SCAN` | `true` | Strict boolean. For direct joins, when verification starts, check the joiner's bio, personal channel title and username, and up to 5 personal-channel posts against destinations confirmed as spam in this group. A hit sends a passing verification to review and adds 2 points to that member's later messages. |
| `GATE_BIO_DENYLIST` | empty | One list of comma-separated SHA-256 hashes for all explicitly allowed groups except the admin chat. Hash the UTF-8 string `gate-bio-v1:<destination>` without a newline. Use the lowercase Telegram username without `@` or the case-sensitive `t.me/+InviteCode`. Keep real entries private. |
| `ATTEST_MODE` | `log` | `off` or `log`. `log` stores the Mini App's client-environment report with the session and adds it to the verdict log line. It never changes a verdict. |

The denylist requires `ACCOUNT_SCAN`, explicit `ALLOWED_CHAT_IDS`, a separate admin chat, and `confirmed` or `enforce`. It works with the decision AI off. After muting a new member, the bot checks the bio before sending the verification prompt. If a service message arrives first, the bot needs a matching direct join update before it can remove the prompt and ban. An exact match triggers a permanent ban and message removal. Unbanning cannot recover messages. Approved members and previous direct verification passers are exempt. If the profile is unavailable, normal verification continues.

To prelist the fictional bio destination `@example_seller`, compute SHA-256 locally over `gate-bio-v1:example_seller`.
Append the 64-digit hex digest to the private `GATE_BIO_DENYLIST`, separating entries with commas, and restart the bot.
No sample post is needed. A Gemini verdict does not edit this list. To teach the bot from a real message,
confirm the ad on its [review card](moderation.md#admin-cards).

## Raid mode

Raid settings take positive integers, with the pass percentage also accepting zero. Join windows count distinct direct joiners subject to the gate in each group independently. The five-minute trigger also requires enough resolved sessions and a low pass percentage. A Telegram 429 on a verification prompt requires enough joins in the 60-second window.

| Name | Default | Meaning |
|---|---|---|
| `RAID_JOINS_PER_MINUTE` | `10` | Activate raid mode at this many distinct gated direct joiners in a rolling 60 seconds. |
| `RAID_JOINS_PER_5_MINUTES` | `15` | Require this many distinct gated direct joiners in a rolling 300 seconds for the outcome-based trigger. |
| `RAID_MIN_RESOLVED_OUTCOMES` | `10` | Require this many resolved direct sessions in the last `300 + VERIFY_TIMEOUT` seconds for the five-minute trigger. |
| `RAID_MAX_PASS_PERCENT` | `20` | Maximum percentage of resolved sessions that may have passed for the five-minute trigger. Accepts integers from 0 to 100. |
| `RAID_RATE_LIMIT_MIN_JOINS_PER_MINUTE` | `5` | Require this many distinct gated direct joiners in the last 60 seconds before a Telegram 429 on a gate prompt activates raid mode. |
| `RAID_MIN_SECONDS` | `600` | Minimum duration before an automatically activated raid can end. |
| `RAID_END_BELOW_JOINS_PER_5_MINUTES` | `5` | End an automatic raid once the minimum duration has elapsed and the rolling five-minute count is strictly below this number. |

See [Raid mode](overview.md#raid-mode) for verification behavior and admin controls.

## Cap

| Name | Default | Meaning |
|---|---|---|
| `CAP_INTERNAL_URL` | `http://cap:3000` | capd base URL on the private network (http or https, no query or fragment). |
| `CAP_SITE_KEY_NAME` | `zeta-gate` | Name of the capd site key the bot creates or reuses. |
| `CAP_HASHWX_DIFFICULTY` | `1000000` | HashWX difficulty set on the site key. |
| `CAP_BLOCK_AGENTS` | `identified` | capd `blockAgents` value. |
| `CAP_BEHAVIOR` | `report` | capd `behavior` value. `report` analyses and reports without blocking in capd; the bot decides from the reported markers. |
| `CAP_DETECT_AUTOMATED_INTERACTIONS` | `true` | Strict boolean. capd `detectAutomatedInteractions`. |

At startup the bot logs in to capd and sets the client-IP header and self-hosted widget files (widget 0.1.65, WASM 0.0.8, tested with capd 4.0.23), keeps capd analytics for 30 days and anonymises them after 7, and applies the site-key settings above, plus instrumentation, automated-browser blocking and a CORS origin of `PUBLIC_BASE_URL`. If the stored site secret was sealed with a different admin key, the bot rotates the secret and logs a warning.

## Verdict rules and limits

| Name | Default | Meaning |
|---|---|---|
| `MAX_CAP_ATTEMPTS` | `3` | Failed Cap verifications per session before it fails; earlier ones ask the member to retry. |
| `MAX_CHALLENGES_PER_SESSION` | `12` | Cap challenges one session may request. |
| `MAX_REDEEMS_PER_SESSION` | `6` | Cap redeems one session may submit. |
| `IP_MAX_USERS_PER_HOUR` | `4` | Distinct accounts that may verify from one IP (IPv4 address or IPv6 /64) within an hour; the next one goes to review. `0` or less disables the rule. |
| `RISK_FAIL_DEFAULTS` | `true` | Strict boolean. Include the built-in list of fail prefixes. With `false`, only `RISK_FAIL_PREFIXES` apply. |
| `RISK_FAIL_PREFIXES` | empty | Extra comma-separated marker prefixes that fail verification. They extend the built-in list and cannot remove an entry from it. |
| `RISK_REVIEW_PREFIXES` | empty | Comma-separated marker prefixes that send the session to admin review. Fail prefixes are checked first. |
| `REVIEW_CARDS_PER_CHAT_PER_10MIN` | `5` | New review prompts per group per 10 minutes for direct joins. Beyond that, the page answers `429 review_busy`. |
| `RATE_LIMIT_MAX_KEYS` | `200000` | Capacity of the per-IP and per-session rate-limit map; must be positive. When full, untracked keys fall under the route-wide ceilings only. |

Built-in fail prefixes: `cdp_`, `stealth_descriptors`, `attach_shadow_patched`, `document_intercepted`, `html_automation_attr`, `agent:`, `bh_untrusted_activation`, `behavior:no_interaction`, `behavior:automated`, `bh_hidden_activation`, `bh_replayed`, `bh_malformed`. The markers `injected_globals`, `bh_touch_geometry` and `behavior:suspicious` never fail or review, whatever the lists say. Checks run in this order: fail prefixes, review prefixes, the per-IP farm rule, then pass.

Every verdict logs one `cap verdict` line with the outcome, the reason and every marker capd reported. If real members fail on a built-in prefix, set `RISK_FAIL_DEFAULTS=false` and list the prefixes you still want in `RISK_FAIL_PREFIXES`; to send that marker to review instead, also add it to `RISK_REVIEW_PREFIXES`.

## Network and server

| Name | Default | Meaning |
|---|---|---|
| `TRUST_CLOUDFLARE` | `true` | Use `CF-Connecting-IP` when the proxy-resolved peer is a Cloudflare edge. |
| `REQUIRE_CLOUDFLARE` | `false` | Answer `403` to every request that did not come through Cloudflare, except `/healthz`. |
| `TRUSTED_PROXY_CIDRS` | empty | Comma-separated networks whose `X-Forwarded-For` is trusted, e.g. `10.0.1.0/24`. Bare IPs become /32 or /128; an invalid entry stops startup. Empty trusts any private peer. |
| `WEB_HOST` | `0.0.0.0` | Listen address. |
| `WEB_PORT` | `8080` | Listen port, also used by `zeta-gate healthcheck`. |

## Community `/kick`

| Name | Default | Meaning |
|---|---|---|
| `KICK_MIN_DAYS` | `30` | Days in the group, as observed by the bot, before a member may use `/kick`. |
| `KICK_TARGET_MAX_DAYS` | `30` | Members may only target accounts that joined less than this many days ago. |
| `LEGACY_INITIATOR_ALLOWED` | `true` | Members whose join the bot never saw (they were in the group before the bot) may start a `/kick` with the slowest cooldown. |

The Bot API does not report join dates, so the bot can only count tenure from joins it has seen. The help texts state "30 days" literally and do not follow these two variables.

## Moderation

| Name | Default | Meaning |
|---|---|---|
| `MODERATION_MODE` | `confirmed` | Default mode for groups without an override. See [Moderation](moderation.md) for `off`, `shadow`, `confirmed` and `enforce`. |
| `MODERATION_MODE_OVERRIDES` | unset | Comma-separated `chat_id:mode` pairs, e.g. `-1001234567890:shadow,-1009876543210:enforce`. Surrounding whitespace is allowed. An empty value uses the default mode for every group. Duplicate IDs and malformed pairs are startup errors. |
| `GROUP_LANGUAGE` | `zh-TW` | Default language for group-facing gate prompts and public notices in groups without an override; admin controls and admin-chat cards stay `zh-TW`. Accepts `zh-TW`, `zh-CN`, `en`, `ja`, `ru` (case-insensitive). Surrounding whitespace is allowed and an empty value uses `zh-TW`. Unknown or invalid values are startup errors. |
| `GROUP_LANGUAGE_OVERRIDES` | unset | Comma-separated `chat_id:tag` pairs, e.g. `-1001234567890:zh-CN,-1009876543210:ja`, overriding `GROUP_LANGUAGE` for specific groups (group-facing gate prompts and public notices only; admin controls and admin-chat cards stay `zh-TW`). Accepts `zh-TW`, `zh-CN`, `en`, `ja`, `ru` (case-insensitive). Surrounding whitespace is allowed and an empty value uses `GROUP_LANGUAGE` for every group. Duplicate IDs, malformed pairs and unknown or invalid tags are startup errors. |
| `SHARED_CONFIRMATION_GROUPS` | unset | Semicolon-separated pools of comma-separated chat IDs, e.g. `-100111,-100222;-100333,-100444`. Leave empty to disable sharing. Each pool needs at least two distinct nonzero IDs from an explicit `ALLOWED_CHAT_IDS`. No ID can occur twice or be `ADMIN_CHAT_ID`. Malformed pools are startup errors. |
| `ADMIN_CHAT_ID` | unset | Chat that receives moderation cards, e.g. a private admin group `-1001234567890`. Unset: no cards, except in `enforce` mode, where cards go to the group itself. |

When a new member joins a gated group, the gate prompt always shows the group's configured language first. If the member's Telegram `language_code` maps to a different supported locale — or is absent or unsupported, in which case English is used — a second section is appended in that language and the verify button becomes bilingual. When the member's language matches the group language, the prompt stays single-section with a monolingual verify button.

Member-facing private replies (`/start`, `/help`, the Mini App open button, link errors and already-passed notices) use the Telegram `language_code` reported in that private message, falling back to the session's group language (or global `GROUP_LANGUAGE` when there is no valid session). Later pass/fail DMs after Mini App completion use the session's group language.

Telegram `/help` replies and private `/start` replies that show help use Rich Markdown without a keyboard.
Group help follows the group's language. The management guide in the configured private admin chat stays
in Traditional Chinese. In groups, the bot replies in the same topic and schedules the command and reply
for deletion after 60 seconds. Only an explicit rich-format rejection triggers a plain-text retry in the same
chat. Verification links (`/start v_…`) still use HTML and keep the Mini App button when applicable.

The verification Mini App chooses its initial language from the signed `initData` `language_code` using the same language mapping rules as the gate prompt, except that a missing or unsupported language falls back to the session's group default (`GROUP_LANGUAGE_OVERRIDES`, or global `GROUP_LANGUAGE`) rather than English. A visible language switch on the page lets the member override that hint for the current verification session; the selection is stored in browser `sessionStorage` and sent on API requests via the `X-Gate-Lang` header so server status and error messages use the chosen language. The troubleshooting page (`/help`) follows the `?lang=<tag>` query parameter (defaulting to `zh-TW` when missing or unsupported) and provides its own language switch.

## Decision AI

| Name | Default | Meaning |
|---|---|---|
| `LLM_MODE` | `off` | `off`, `shadow` or `assist`. Even in `shadow`, Gemini receives full eligible text and links, including hidden URLs and any sensitive data. See [Decision AI](decision-ai.md). |
| `LLM_PROVIDER` | `gemini` | Primary provider, either `gemini` or `openai`. If you specify only a fallback, the other provider becomes primary. |
| `LLM_BIO_CHAT_IDS` | empty | Groups where Gemini may receive full bios, including links and personal information, before the direct join prompt and after a moderator removal. Post assessments after removal may also include the bio. Requires `ACCOUNT_SCAN=true`. See [privacy](privacy.md#profile-and-media-checks). |
| `LLM_MEDIA_CHAT_IDS` | empty | Groups where Gemini may receive the original attachment bytes with a caption. Shadow mode also sends data. See [privacy](privacy.md). |
| `LLM_BAN_CHAT_IDS` | empty | Groups that permit permanent removal with both strong Gemini evidence and independent corroboration. Requires `LLM_MODE=assist` and effective `enforce` moderation. |
| `LLM_FALLBACK_PROVIDER` | `openai` when both settings are omitted | Must differ from the primary. An empty value or specifying only the primary disables fallback. |
| `LLM_DELETE_THRESHOLD` | `0.7942142` (gemini), `0.72` (openai) | Delete cut from 0 to 1 for the primary provider. Leave empty to use the calibrated default. |
| `LLM_REVIEW_THRESHOLD` | `0.60` | Review cut for the primary provider; must not exceed the delete cut. The fallback always uses its own defaults. |
| `OPENAI_API_KEY` | unset | Needed when OpenAI is the primary or the fallback, or for phrase and feature proposals from the pattern learner. |
| `GEMINI_API_KEY` | unset | Needed when Gemini is the primary or the fallback. Sent in a header, never in the URL. |
| `LLM_DAILY_CALLS` | `300` | Outbound calls per UTC day, all providers together. Cache hits are free. `0` or less makes no calls. |
| `LLM_TIMEOUT_MS` | `1500` | Per-call deadline in milliseconds, clamped to 1 to 60000. One assessment allows one deadline per configured provider plus 250 ms in total for local work. |
| `LLM_COMBINE` | `single` | Accepts `single`, `and`, `or` and `mean`, but only `single` is implemented; any other value logs a warning and runs one provider (plus the fallback). |

The three optional group lists take comma-separated negative IDs. Each feature requires Gemini as primary, an allowed source group with moderation and the judge enabled, and a separate admin chat. The lists control data transfer and actions independently. They do not control the shared manual denylist.

To switch an existing installation, set `LLM_PROVIDER=gemini` and `LLM_FALLBACK_PROVIDER=openai`. Review any custom thresholds because they apply to the new primary. Set `LLM_FALLBACK_PROVIDER=` if the OpenAI key is for the learner only.

If `LLM_MODE` is not `off` but the primary key is missing, the AI stays off and a warning is logged. A fallback without a usable key is dropped with a warning.

One configured teaching pool with primary Gemini in `assist` mode also enables
[automatic teaching after a removal](moderation.md#automatic-teaching-after-a-removal) for its `confirmed`
and `enforce` sources. Review the [48-hour history and data sent to Google](privacy.md) before enabling it.

## Pattern learner

| Name | Default | Meaning |
|---|---|---|
| `LEARNER_PROFILE_LOOKUPS_PER_HOUR` | `180` | Shared hourly budget for join-time, ordinary and all sample profile lookups. `0` disables lookups. |
| `LEARNER_TRUSTED_SAMPLE_PER_DAY` | `120` | Shared UTC-day limit across groups for trusted samples, name-review controls and [current-member controls](pattern-learner.md#current-member-controls). Explicit settings such as `30` override the default. `0` disables all three. |
| `LEARNER_NEW_ACCOUNT_ID_CUTOFF` | `8000000000` | Positive integer. The learner derives the new-account feature at mining time for Telegram user IDs at or above the cutoff. |
| `JOIN_RULES` | `auto` | `auto` enables activation. While the learner is running, an active rule can ban in an Enforce or Confirmed group whose `ADMIN_CHAT_ID` points to a different chat. Without that destination, matching rules only observe. `shadow` records would-be hits only and refuses activation. `off` disables join rules (no mining, hits or bans). Local mining, join-time profile collection and enforcement require `LEARNER_MODE=on`. Other values are startup errors. |
| `JOIN_RULE_RAID_BAN_CEILING` | `50` | Positive integer. Suspend a rule when it has permanently banned this many distinct accounts during raids across all groups in the rolling last 60 minutes. |

Local learner capture and join-rule mining run without `OPENAI_API_KEY` when `LEARNER_MODE=on` and
`JOIN_RULES` is `auto` or `shadow`. AI phrase and feature proposals require `ADMIN_CHAT_ID` and `OPENAI_API_KEY`.

[Local feedback](pattern-learner.md#local-feedback) needs `LEARNER_MODE=on`, a separate admin chat
and Confirmed or Enforce mode. No OpenAI key is required. `LEARNER_PROFILE_SIGNALS=on` enables
profile feedback for sweep ordering. With `JOIN_RULES=auto`, it also enables gated direct join reviews
and automatic bans for [learned name patterns](pattern-learner.md#learned-name-patterns).
Message feedback can reuse an existing Gemini text score only in `LLM_MODE=assist`.

The default 180 lookups per hour reserve 30 slots (one sixth) for sampling. Raising the daily limit
leaves the hourly rate and Telegram rate-limit backoff unchanged. At hourly rates of two or more,
enabled sampling reserves at least one slot. See the
[pattern learner settings](pattern-learner.md) for the reserve formula and profile lookup priorities.

### Local avatar style

By default the bot downloads no avatar images. To enable [style hints](pattern-learner.md#avatar-style),
review the OpenRAIL terms and download the pinned
[deepghs/anime_real_cls model](https://huggingface.co/deepghs/anime_real_cls/blob/097a6c1e9e62866a435810c883a45a7cb2c7077d/mobilenetv3_v1.4_dist/model.onnx).
The repository and container image omit the weights. Place a regular file named `avatar-style.onnx` beside
the database at `DB_PATH` and restart. The bot checks SHA-256
`c02d68cc7f56dbcbcd4f41a10df190385c1f963f22c4eefb8d162869800ed3b0` before loading.
If loading fails, the bot skips thumbnails. On Linux it disables process core dumps before loading.
Use a host without disk-backed swap to keep image data off disk.

Set `LEARNER_MODE=on` and `LEARNER_PROFILE_SIGNALS=on`. Live hints require the profile worker
(`LEARNER_PROFILE_LOOKUPS_PER_HOUR` above zero and either join rules enabled or valid learner credentials).
Only allowed groups with moderation enabled qualify. The admin chat and profile attribution test chats are excluded.

## Storage and logging

| Name | Default | Meaning |
|---|---|---|
| `DB_PATH` | `/data/gate.db` | SQLite file. The parent directory is created if missing. |
| `LOG_LEVEL` | `INFO` | One of `NOTSET`, `DEBUG`, `INFO`, `WARN`, `WARNING`, `ERROR`, `FATAL`, `CRITICAL`. |

Logs go to stdout and include only this crate's own events; transport logs from third-party libraries, which could contain request URLs, are not emitted. Secrets are redacted from the settings dump.
