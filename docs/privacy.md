# Data and privacy

English · [正體中文](zh-TW/privacy.md) · [README](../README.md)

Everything is stored in the SQLite file at `DB_PATH`. Pruning runs at most every 10 minutes.

| Data | Kept |
|---|---|
| Verification sessions: chat id and title, user id and name, status, reason, risk markers, IP bucket of the page open, User-Agent (up to 300 characters), the environment report (with `ATTEST_MODE=log`), the account-scan flag | 30 days after creation |
| IP bucket per verification step | 24 h |
| Digests binding Cap challenges and tokens to sessions | 6 h |
| Verification failure times | 30 days |
| Queued permission changes | 30 days after creation |
| Message index (chat, message id, sender id, date) used to delete a user's recent messages | 48 h |
| Join and voluntary departure evidence used for the 10-second first-message rule | 48 h |
| `/kick` confirmations / cooldowns | 24 h / until expiry |
| [Review group `/kick`](moderation.md#permanent-bans-from-the-review-group) replay protection (`central_kick_commands`) stores the review group ID, command message ID and claim time. | Eligible for cleanup 30 days after the claim. The same Telegram message cannot repeat a claimed action. |
| For sweep replies, `central_kick_pending` links those two IDs to the batch, card version and user ID. The sweep entry records the attempt and starts with an uncertain outcome. | The bot removes the link when it saves the outcome. Interrupted links disappear when the command or sweep entry is pruned. An uncertain result is not retried automatically. |
| Active moderation mutes and the permissions to restore | Until expiry |
| Scored message revisions: digest, destinations, score. Flagged revisions (score 4 or more, or any registry or campaign hit) also keep the reasons and the message text | 48 h |
| Moderation cases, labels, and the flagged revision behind each case **including its message text** | 30 days |
| Spam registry: destinations and fingerprints | 7 days (provisional), 30 days after the last hit (confirmed) |
| Decision-AI verdict cache / daily call counts | 1 to 7 days / 31 days |
| Pattern learner examples (including normalised text), hits (without text), runs, proposals and call counts | 30 days |
| Local feedback receipts (`learner_feedback_receipts`) store group ID, account ID, membership episode, decision time and removal or release. At most one receipt per episode. | Pruned after 30 days or deleted with the membership record, whichever comes first. |
| Pending feedback restores (`learner_feedback_restores`) link a permission action ID to a group, account and membership episode. | Removed on successful settlement. Cleanup drops links to actions no longer pending or at least 30 days old. Deleting the action or episode also removes the link. |
| Learner review excerpts and revision snapshots | 48 hours after the last hit |
| Learned patterns, rule states and global pause flag | Kept across restarts |
| [Emoji observations](pattern-learner.md#exact-emoji-rules) in learner records store a group-keyed HMAC of the name's emoji sequence and a reference to the exact status rule. Known absence and unknown values are distinct. The learner saves no raw name or emoji sequence. | Retained with the membership record. Each recorded activity extends expiry to 30 days after that activity. Once a departure, outcome or reversal is recorded, the 30 days run from the latest of those events. |
| Group activity (`join_rule_activity`) stores the group ID, UTC hour, sample time and aggregate speaker and passer counts. This table stores no individual account IDs or messages. Historical estimates use retained records and do not create hourly samples. | Each hourly sampling run retains the latest 96 hourly buckets. |
| Initial shadow proposal estimates (`join_rule_activity_seed`) store the database's first measurement time and, for eligible groups, the group ID and peak historical speaker and passer counts. Speaker counts use membership and daily activity records. | The first measurement time persists across restarts. Sampling clears the group estimates once 72 hours have elapsed since that measurement. |
| Join rules (`join_rules`): trait keys, account-ID cutoff, evidence group, rule ID and state, timestamps, aggregate proposal counts, hourly shadow rate and suspension reason. Exact emoji keys include the source group and the name emoji HMAC or status rule number. | Kept across restarts |
| Join-rule hits (`join_rule_hits`): rule, chat, and account IDs, action key, first/last hit timestamps, latest raid and non-raid ban times, raid ID and start time for the latest ban if applicable, the verification session ID for holdouts, and any saved prior permissions from older recovered bans | 30 days since last hit for disabled rules, 90 days for other rules. Ban hits and their notices stay while the corresponding ban record exists. Saved permissions can be queued for restoration when an administrator releases the recovered ban. |
| Pending join-rule bans (`join_rule_pending_bans`): group, account, and rule IDs, request and observation timestamps, the original Telegram join timestamp, the originating join's Telegram update ID (`join_update_id`), other matching rule IDs, raid ID and start time if applicable, card delivery attempts and next retry, and prior permissions if the bot muted the member. Older rows may also contain the time of a follow-up ban request. | Survives restarts. An open review row is kept until a human resolves it or a newer processed join or independent ban supersedes it. Leaving the group and the passage of time do not expire it. Saved permissions can be queued for restoration at release or passed to a new gate session if the verification mute is still in effect. |
| Native ban markers (`join_rule_native_bans`): group and account IDs, human actor ID if known, and Telegram ban time | Latest native ban per group and account, eligible for pruning after 24 hours. Used to recognize a ban and unban by the same moderator as a kick. |
| Raid-rule totals (`join_rule_raid_counts`): raid and rule IDs and a permanent ban count. The raid record also stores when the last interim card was sent. | Kept with the raid record, pruned 30 days after raid end. |
| Open holdout reviews (`join_rule_holdout_reviews`): rule, verification session, group and account IDs, pass time and the start of the reviewed activation | Cleared when the rule resumes, is suspended or disabled, or starts a fresh shadow period. Each pass has a 24-hour deadline checked by the verification sweep. A confirmed review can remain open until any later outstanding reviews are settled. |
| Native holdout release replay marker (`sessions.native_holdout_release`): Telegram update ID, automated or human release, and IDs of rules it put under review or suspended | Same retention as the verification session. Used to recognize a replay of that release. |
| Join-rule exemptions (`join_rule_exemptions`): originating rule, chat, and account IDs and expiry | 24 hours after release, then eligible for pruning. Covers all rules in that chat. |
| Join-rule appeals (`join_rule_appeals`): account, rule, and chat IDs, with ban and submission timestamps | Until the ban is released or superseded |
| Join-rule appeal rate limit (`join_rule_appeal_rate`): account ID and most recent submission timestamp | 24 hours, then eligible for pruning |
| Members: observed join time, username, display name, first seen, clean-message count, approved flag | **Not pruned** (needed for tenure and `@username` lookup) |
| Bans made through the bot (name, username, time, actor, rule ID for join-rule bans and an optional random `unban_stamp` identifying this ban). A replacement ban gets a new stamp. Migration leaves older records unstamped. | Until unbanned |
| Chat ids and titles | **Not pruned** |
| [Manual examples](moderation.md#manual-examples) (`teaching_samples`): sample ID, scope digest, mode, format, keyed fingerprints, optional score, command message ID and creation time. | Survive restarts until removed from that scope. |
| [Teaching originals](#teaching-originals) in the same SQLite database include readable text, bios, captions and URLs. | Manual copies follow their sample. Automatic copies follow each individual source. Neither has a fixed expiry. |
| Replay protection (`teaching_commands`) stores review group ID, command message ID and an optional sample reference. | Removal clears the reference. The two IDs remain so replaying an old command cannot restore the sample. |
| Manual duplicate counts (`teaching_duplicates`) store a scope, an existing material fingerprint and the count. | Removing the final use of a material clears its count. No historical message content is needed. |
| [Member sweeps](pattern-learner.md#member-sweep) and A/B nominations store source and review chats, operator, card binding, member IDs and names, membership history references, evidence or nomination labels, selections, attempts and outcomes. Each entry’s optional `action` records a temporary removal (`kick`) or permanent ban (`ban`). Older results may lack this field. | Newly bound pending cards have no fixed expiry. Closed batches are eligible for cleanup 30 days after closure. Unbound batches expire after 15 minutes. Older bound cards retain their original expiry. |
| Sweep entries may temporarily store usernames. New cards link names by numeric user ID. | The bot clears the username when a button or reply command reserves the entry for action, when a standalone ban resolves it, when the batch closes or at the next cleanup after 15 minutes from creation. Previously sent Telegram messages may retain a username link. |
| [Emoji statuses](moderation.md#emoji-statuses) store keyed hashes for matching, rule numbers, source flags and event times. `status_rules.display_emoji_id` also keeps the selected Telegram design ID for owner previews. Account identifiers and other designs in the same set remain hashed in the status tables. | The preview ID follows the rule. Explicit rules and their set snapshots last until removal. Evidence and withdrawal markers expire after 30 days. Periodic cleanup removes unused automatic rules. |

Unflagged revisions in SQLite keep only a digest, destinations, the score and a category list. capd keeps its own analytics for 30 days and anonymises them after 7 days (set by the bot). The decision AI receives message text only when it is enabled.

When Gemini assesses a message, sale, attachment caption or teaching example, Google receives the full
eligible text and available link targets, including URLs hidden behind text. Ordinary message checks
can also send eligible inline-bot button URLs with their query parameters, which can contain signed
access links. Manual teaching keeps these buttons local. Ordinary edit checks can
include the available previous text. The bot cannot reconstruct missing history.
The content itself may reveal personal information or credentials, even in
shadow mode. See [Decision AI](decision-ai.md) for OpenAI's separate input limits.

### Teaching originals

**Successful manual submissions and accepted automatic examples save readable originals by default.**
These can include the selected text, bio, media caption, handles and URLs, including hidden links and
sensitive query parameters. The bot does not retain attachment files with the example. Clearing a
Telegram message does not delete its saved copy. Protect the database and its backups. Older backups
may still contain withdrawn material.

- Removing a manual sample deletes its copy in `teaching_manual_originals(sample_id)`.
- Each automatic source has its own copy in `teaching_auto_originals(sample_id, account)`. When a source
  becomes invalid or an unban withdraws its evidence, its copy is deleted independently of other sources.

`/teachall list [page] [keyword]` searches locally without calling a model or changing how fingerprints
match for moderation. It accepts text fragments, URLs and handles. The list omits the body. A view link
opens a private chat where the bot checks the current review group owner and the same sharing pool again
before sending the saved original. The search command itself is visible in the review group.

Older examples with fingerprints alone can still match a complete text or destination, but partial
searches may miss them. There is no automatic backfill. A valid resubmission can fill a missing original.
The [host maintenance tool](moderation.md#host-maintenance-and-manual-nominations) offers a read-only
`originals` inventory and requires explicit application to backfill available material.

### Removal history

Groups using [automatic teaching](moderation.md#automatic-teaching-after-a-removal) also keep a **memory-only**
window of eligible posts, including posts initially scored as clean. This includes the author's text or caption,
link information and, for supported media in opted-in groups, Telegram file references. The bot checks the
original posting date against a 48-hour window, uses the latest eligible version and expires older entries
periodically. The limits are 512 entries per account per group, 4,096 per group, 8,192 total and 16 MiB of
accounted payload. Capacity eviction and restarts can shorten coverage. The bot cannot fetch missing history
from Telegram. When a moderator replies to a source post with `/kick`, the command can supply that specific post.
Replies to review cards identify members through saved bindings. The card text is not submitted as their post.

After a qualifying removal, the bot may send individual posts to Google, including ordinary conversation.
The post text, links and attachments can identify people. Only groups that enable bio assessment can
add the full original bio and fixed account signals. These cover commercial wording in the display name or
username, the presence of a username,
Premium membership, an emoji status and a personal channel. The bot does not attach the actual name,
username, account ID, surrounding conversation or previous revision as context.

Other flags indicate a post selected by a moderator's reply, a rapid edit and an earlier matching example
with that editing pattern. For an accepted example, SQLite keeps a yes/no flag per source for a change
from an observed ordinary post to an ad within 1 to 60 seconds. The flag stores no earlier text.
Unbanning withdraws the account's contributions and associated flags in the source group. It cannot recall
data already sent to Google.

SQLite records the source account as a keyed hash scoped to the group, together with event times, job
identifiers, sample references, scores and whether the evidence depended on an owner example.
Automatic samples use the same keyed fingerprints as manual examples. Support persists across restarts
until withdrawn. The latest event time prevents replay. Temporary
keyed withdrawal markers prevent pending jobs from restoring a sample removed by the owner.

Short text templates use keyed fingerprints of normalized wording and the positions and types of visible
destinations. The separate `templates` backfill verifies supplied text locally. It stores only the template fingerprint,
including an inactive marker for ineligible wording. For template-dependent sources, `copy_anchor` identifies
the supporting owner example, `copy_score` keeps the original Gemini verdict, and `score` holds the
review-only contribution capped at 0.979. Withdrawing that source removes these values.

### Profile and media checks

The shared profile denylist compares hashes locally. An exact blacklist match requires no Gemini call.
The bot can store a chat-keyed HMAC of the destination with its existing membership episode.

**Google receives the entire original bio, including links, contact details and any sensitive information
in the text**, whenever Gemini assesses a bio. At join time, the bot checks eligibility locally and
blocks transmission if it detects suspected credentials. Two checks require both `LLM_BIO_CHAT_IDS` and
`LLM_BAN_CHAT_IDS` with Assist and Enforce. One tells Gemini that a manual blacklist template has a changed
destination. The other tells Gemini that the status matches an owner-selected emoji when the bio shows
a non-exempt URL or Telegram contact.
See [Decision AI](decision-ai.md).

After a qualifying removal in an opted-in group, the bot sends each available nonblank bio for a
separate assessment and may include it in full with each eligible post. Local filters can prevent
the bot from learning a bio after assessment. They do not redact the request.

Host [maintenance](moderation.md#host-maintenance-and-manual-nominations) takes sensitive inputs through
standard input. Keep them out of command arguments and logs. A profile recheck requires the supplied
bio to match the stored HMAC from the confirmed removal and sends the complete supplied bio
to Gemini. The separate `profile_teach` operation verifies the current ban with Telegram and uses only an
unexpired cached verdict. It sends no new request to Gemini. Sweep cards send member names, numeric IDs
and profile links to the private review group.

Opting into media assessment sends the actual attachment bytes and caption to Google, even in shadow mode. A file may contain faces, voices, text or metadata that identifies someone. The bot does not store the bytes, download link or Telegram file ID in moderation records. It stores a chat-keyed HMAC of the media identity with the revision. An archived case can retain that snapshot for 30 days. A matching verdict cache entry contains a digest and a score.

Before enabling these checks, notify members and review [Google’s API data terms](https://aistudio.google.com/docs/terms) for the project you use. The bot cannot redact speech or content inside a file.

A member's Telegram `language_code` — including the `language_code` carried in signed Mini App `initData` — is used only in memory to pick display text for gate prompts, private replies and the initial Mini App language; it is never written to SQLite, logs or pattern-learner features. An in-memory counter tracks how many gated join updates carried a `language_code` out of total gated joins since process start and is shown to admins in `/digest`; it never records which language was reported. If a member changes language with the Mini App's in-page switch, the choice is kept only in browser `sessionStorage` for that verification session and sent in the `X-Gate-Lang` header without any server-side storage.

[Local feedback](pattern-learner.md#local-feedback) reuses existing decisions, profiles and message revisions
without sending another request to a model. The in-memory message cache holds trigram hashes and vote
references. A profile card binds the observed identity and rule pair with a group-keyed fingerprint.
The `/learned feedback` report shows group IDs, aggregate counts and signal labels in the review chat.
Only retained original text from qualifying automatic `/kick` teaching can supply that source's
Gemini score. A group-keyed HMAC links it to the removed account. Messages confirmed from
feedback-only cards stay out of OpenAI phrase proposals, including after backfill. Independent
decision AI and automatic teaching requests still follow their own settings.

Join-rule mining and shadow checks run locally. Mining uses captured flags and chat-keyed HMACs from the learner
tables. Exact name emoji rules keep the sequence HMAC in the rule key. Rule and hit tables omit raw names,
bios and message text. The admin announcement
contains trait labels and aggregate counts. The learner state keeps the last input check time, last successful
mining time, input fingerprint, and aggregate gate diagnostics across restarts. Holdout selection reuses the admin
chat's server-side learner HMAC key from SQLite with a versioned holdout label and the group and account IDs.
The bot computes the holdout digest in memory and stores the resulting hit when applicable.

[Current-member controls](pattern-learner.md#current-member-controls) are stored separately in
`learner_control_profiles`. Each observation expires after 30 days or when its membership record is deleted,
whichever comes first. It records group, account, episode, time, name categories, username and Premium flags,
chat-keyed name emoji and avatar HMACs, exact status rule number, photo count bucket, bio and personal
channel flags, and optional local avatar style and model SHA-256. The bot verifies current membership
and role with Telegram. Each observation stands alone and never changes the join record.

For activity checks, `learner_control_activity` stores one row per UTC day, group, account and membership
episode. It records the first and last qualifying post times (`first_at`, `last_at`), the latest adverse
observation (`blocked_at`) and the Telegram posting time of the latest qualifying message that earned
clean-message credit (`credited_at`). Times are in seconds. The table stores no message text or links.
The check looks back 30 days.
Cleanup removes whole UTC days before the day containing the cutoff, so part of that boundary day
can remain longer than 30 days. Deleting the membership record also removes its activity rows.

For name-review controls, the bot keeps one additional observation per group and member for up to 30 days.
It records the membership episode, time, name category, presence of a username, photo count bucket and
bio flags. The bot checks the member's current role before collecting these details. The observation stays
separate from the original join and cannot become evidence for an automatic ban.

Name review compares existing same-group ban names in memory. [Learned name patterns](pattern-learner.md#learned-name-patterns)
reuse existing group records in memory without storing another copy of names or sending them to a model.
The learner stores a name category with each
observation and compares chat-keyed hashes of Telegram photo identifiers. Names stay out of the model.

With [local avatar style](configuration.md#local-avatar-style) enabled, the bot downloads thumbnails
from Telegram and processes them in memory. It neither saves the images nor sends them to an external
model. `learner_avatar_styles` stores the group, account, membership episode, photo identifier HMAC,
style, model SHA-256 and classification time for up to 30 days. A sweep card keeps its original hint
under the separate batch retention policy above.

A completed sweep may send the private review group a read-only HTML copy of
the candidate names, user IDs, scores, reasons and links to the review cards. The report is generated in memory.
Downloaded copies can outlive Telegram access and reflect the original scan. Keep them private.

For review cards, the bot uses names from the current event when available. It can fill gaps from the same
group's chat, member, ban or verification records, including a saved username. If a name is still missing,
the bot may call Telegram's `getChat` or `getChatMember` with a 750 ms timeout per call. The bot does not add
these display labels to model inputs or learner storage.

Pending join-rule ban records omit names and raw profile data. At delivery, the admin card shows the group
and member names when available, along with the group, account and rule IDs. When an administrator chooses
Release, the bot checks live membership with Telegram separately.

The bot does not store or forward an appeal message's contents. It looks up the current ban and sends the admin chat
the account, group and rule criteria. The appeal record is tied to the current rule ban in that group and is cleared
when the ban is released. A separate account timestamp enforces the limit of one new appeal card per 24 hours
across all served groups, even after the corresponding ban is released.

The verification page footer tells members: 「由 Cap 工作量證明驗證，不使用 Cookie、不追蹤。為防止濫用，會暫時記錄你的 Telegram ID、IP 與瀏覽器資訊，最多保留 30 天。」 It describes the verification data. The member, username and chat records above are kept without a time limit, and flagged message text stays with a moderation case for 30 days. Make sure what you tell your members matches this.
