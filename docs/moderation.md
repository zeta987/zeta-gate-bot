# Moderation

English · [正體中文](zh-TW/moderation.md) · [README](../README.md)

## Modes

`MODERATION_MODE` supplies the default for each group. `MODERATION_MODE_OVERRIDES` takes precedence for the originating group, including when cards go to `ADMIN_CHAT_ID`.

| Mode | Records cases | Automatic actions | Cards |
|---|---|---|---|
| `off` | No | None | None |
| `shadow` | Yes | None | To `ADMIN_CHAT_ID`, if set |
| `confirmed` (default) | Yes | Ban tier only | To `ADMIN_CHAT_ID`, if set |
| `enforce` | Yes | Ban tier and delete-and-mute tiers | To `ADMIN_CHAT_ID`, or to the group itself when unset |

An automatic ban audit card is headed `🔨 廣告來源已封鎖` and contains an Undo button. A case the bot did not act on produces a review card, headed `🛡️ 廣告審核（影子模式）` in `shadow` and `confirmed` mode and `🛡️ 廣告審核` in `enforce` mode. With the defaults (`confirmed`, no `ADMIN_CHAT_ID`), review cases are stored without a card and automatic bans post a short group notice that is deleted after 60 s. A post-and-leave ban also posts its Undo audit card in the group.

In `confirmed` and `enforce` modes, a qualifying first-message post-and-leave can trigger a ban at any score. The ordinary campaign ban requires [confirmed evidence](#learning). The optional [Gemini policy](decision-ai.md) can also ban in explicitly enabled `enforce` groups when a strong verdict agrees with independent evidence.

## What is scored

Every new message and edit in a served supergroup is scored; an edit that changes nothing or arrives out of order is skipped. Admins, the bot, anonymous admin posts, automatic channel forwards and members still in verification are not scored. A post made as a channel is scored with the channel as the sender. Only the sender's own words count: quoted text and external-reply previews are kept apart, and command text such as `/kick @someone` is removed first.

## Sender tenure

| Tenure | Meaning |
|---|---|
| Veteran | Join observed 30 or more days ago, or approved by an admin (release, undo or `/unban`) |
| Established | Join observed 7 to 30 days ago |
| Recent | Join observed less than 7 days ago, and graduated: at least 1 day of history and 3 clean messages |
| New | Everything else younger, including accounts with no join record first seen less than 7 days ago |
| Unknown | No join record, first seen 7 or more days ago (members from before the bot) |

A clean message is an original (not edited) message with at least 20 letters or digits, a score below 2 and no links or handles; at most one counts per 10 minutes, and repeats within 48 hours do not count. Only **young** senders (New or Recent) face automatic actions or the decision AI. For the score itself, any sender who has not graduated counts as new (+1), whatever their age; older senders who have not graduated can still only reach the Review tier.

## Scoring

When a message has no text, caption or rich text of its own, the bot detects and scores a contact card's name and selected vCard fields, a poll's question and options, or a venue's title and address. These fields can trigger a review and an admin decision can teach the bot their destinations, including a contact's Telegram user ID as `contact:<user_id>`. The fields alone never trigger automatic action, and the surrounding message context is judged by the usual rules. A message with its own text is judged exactly as if the attachment were absent. Contact-card text is normalized and stripped of all numeric characters before it is stored or sent to the AI. Text from these three sources is excluded from fingerprint creation and matching.

Points from the reasons below are added up. Card labels are shown in zh-TW.

| Reason | Card label | Points |
|---|---|---|
| Ad lexicon (selling, calls to action, guarantees, resale, payment services, gambling, porn, jobs, crypto, VPN, plus weak signals) | 廣告用詞 | +2 at lexicon score 4, +3 at 6 |
| An offer to sell cloud keys or a multi-service rate card with explicit business directions to a visible seller handle | 雲端資源銷售及導流 | Raises a lower score to 4 for review |
| Promoted handle or link that is not a known member or allowlisted | 宣傳連結或帳號 | +1 |
| Shared contact card used as the message text (`contact_card`) | 聯絡人名片 | +2 |
| Bot handle or `t.me` invite, with lexicon 4 or more | 機器人連結 | +1 |
| Link framed by pointer emoji, with lexicon 4 or more | 以符號強調連結 | +1 |
| Provisional destination or fingerprint match; or a campaign: 2 or more young accounts promoting the same destination with lexicon 4 or more within 24 h | 符合待確認的宣傳目標 / 符合待確認的訊息指紋 / 多個帳號宣傳相同目標 | +3 |
| Confirmed destination or fingerprint match | 符合已確認的宣傳目標 / 符合已確認的訊息指紋 | +5 |
| An edit within 10 minutes adds a new destination or lifts the lexicon score to 4 | 編輯後新增內容 | +2 |
| Qualifying first-message post-and-leave | 發文後 10 秒內自行退群 | 0 |
| Sender has not graduated / graduated Veteran or approved | 新成員 / 資深或已核准 | +1 / −2 |
| The account scan found a confirmed destination | 個人資料曾出現已確認的宣傳目標 | +2 |

Fingerprints are hashes of character 3-grams. A match needs at least 80% containment. The bot keeps body fingerprints in a separate registry from scoring fingerprints. For the edit-only ban rule, the sender's own text must still match after removing visible destinations and quoted passages, and the confirmed body fingerprint must contain at least 30 distinct grams. Destinations are keyed by exact value and by registrable domain (using the Public Suffix List). `@botfather`, `@stickers`, `@gif`, `@vote`, the group's own username and the bot itself are always allowlisted. The lexicon lives in `data/lexicon.toml` and is embedded at build time.

With `SHARED_CONFIRMATION_GROUPS`, each group can read confirmed destinations (including host aliases), scoring fingerprints and body fingerprints from its pool peers. Each source row needs a live, explicit admin confirmation. Provisional, automatic, member and admin quorum labels cannot supply shared confirmation, and a source group's suspension hides its body fingerprint. The reading group's member handles and contacts, admin contacts and allowlist take precedence. Profile scans, campaign account counts and new labels stay in their own group. Learner rules keep their existing scope. A shared match refreshes the matched source row in place.

Shared confirmations carry full weight in the normal tiers. A case records shared destinations and scoring fingerprints only when no local confirmed destination or scoring fingerprint supports the tier. For a first-message body-edit ban, the local body fingerprint wins when containment and length tie. Such a case records shared evidence only if the selected body fingerprint came from a peer. Cards mark recorded shared evidence with `其他群組已確認` (confirmed in another group).

Legit, Undo and `/unban` revoke recorded shared evidence across the pool by retracting the source labels. Reversing a shared body-edit ban applies the two-hop suspension rule below to the matched template in the source group and to matching families in the reading group. `/unban` processes shared evidence from all of that user's cases in the group, even if Telegram has already lifted the ban or moderation is Off. Shared body-edit ban records can still suspend both families after the case expires, while the source fingerprint is retained.

## Tiers

A lexicon hit, a qualifying edit (`edit_introduced`) or a fingerprint reason (`fp_confirmed`, `fp_provisional`) counts as promotional content. Scoring records one confirmed and one provisional reason per message, so when a destination reason takes that place, the matched fingerprint counts only if it still matches the sender's own text after visible destinations and quoted passages are removed. A destination mention alone can enter Review.

| Sender | Condition | Tier |
|---|---|---|
| Not young | 7 or more | Review |
| Not young | below 7 | None |
| Young | 4 or more, warning context | Review |
| Young | At any score, a qualifying edit of the sender's first observed message within 60 s matches a confirmed ad body | **Ban** and delete the last 48 h of messages |
| Young | Any score, first observed message followed by a qualifying voluntary departure within 10 s | **Ban** and delete the last 48 h of messages |
| Young | below 4, otherwise | None |
| Young | 4 or more, no promotional content | Review |
| Young | 7 or more, promotional content and confirmed campaign evidence | **Ban** and delete the last 48 h of messages |
| Young | 7 or more, promotional content and no confirmed campaign | **Delete and mute for 1 day** |
| Young | 4 to below 7, promotional content and another actionable case from the same sender within the last hour | **Delete and mute for 10 minutes** |
| Young | 4 to below 7, otherwise | Review |

A qualifying edit must meet all of these conditions.

- **Sender and timing.** A young member edits from their own user account within 60 seconds of posting. The bot must have first seen the sender within the 48 hours ending at the check, and no earlier than 120 seconds before the post. Leaving and rejoining preserves the first-seen time. The sender may have at most one clean-message credit, no other indexed non-service message, and no moderation case in the group, including for the same message. Join and departure notices are excluded from the indexed-message check.
- **Original post and edit.** The previous stored revision must be the original, unedited post and the first stored revision, with a clean snapshot and a score below 4. After normalization and keeping letters, digits, `@` and `_`, the edit must add at least 20 characters and at least 80% of the matched template's estimated length (its distinct 3-gram count plus two, rounded up after applying the percentage).
- **Exclusions.** Warning context, carrier text (contact card, poll or venue), any `rich_message` content even alongside text or a caption, forwards, inline bots, and `blockquote`, `expandable_blockquote`, `code` or `pre` entities are excluded. Any line whose first non-whitespace character is `>` or `＞` also excludes the edit.

The 16-gram and marker checks narrow this rule on a best-effort basis. A character belongs to the template if at least one matching 3-gram covers it. A warning or report marker in any run of uncovered characters sends the edit through the normal tiers, as does exceeding 16 distinct 3-grams outside the template. `scam` and `phishing` match anywhere in such a run, regardless of case. Short comments without a marker, such as `笑死`, can still trigger the ban. Undoing a local body-edit ban from its card or with `/unban` suspends the matched template and any body fingerprint in the same group whose shared distinct 3-grams cover at least 80% of either fingerprint. The matched template and confirmed first-hop fingerprints can also suspend siblings when they cover at least 80% of the sibling's grams. The overlap check still applies after case labels expire.

An automatic mute never shortens a longer restriction that already exists, and the member's earlier restrictions are restored when the mute ends or is undone.

### First-message post-and-leave ban

Posting a first observed message and voluntarily leaving within 10 seconds counts as advertising at any content score. The rule works with the optional learner off.

- The sender must be young by age-based tenure and post from a user account without `sender_chat`. At the time of the check, the bot must have first seen the sender within the past 48 hours and no earlier than 120 seconds before the post. The sender can have at most one clean-message credit, no other indexed non-service message in the chat, and no case on another message in that chat.
- A Telegram `chat_member` update must identify the departing user as the actor. The previous status must be `member` or `restricted` with `is_member=true`, and the new status must be `left`. The event time must be 0–10 seconds after the original post. An observed join after the post and at or before the departure blocks the rule. A join in the same second as the post is allowed.

Either update can arrive first. The bot can promote an open or automatically muted case whose revision is still current and that has no human decision, or create a Ban case from the latest stored revision if the message had no case. It checks `getChatMember` first and proceeds only for `left` or `kicked`. Any other status or an API error preserves the existing outcome. `shadow` records the decision without enforcing it or updating an existing card.

In `confirmed` and `enforce`, a successful ban purges the sender's recent messages and produces an Undo audit card with the post-to-leave interval in seconds. Later edits of that message produce no new action or case. Provisional registry learning runs only when the banned revision scored at least 4 under the existing tiers.

### Guards against automatic actions

After the rules and optional decision AI run, these guards reduce a proposed action to Review only when the group's moderation mode would enforce it. Both guards are bypassed for channel senders, for any edit regardless of age, and when the analysis includes `edit_introduced`. Each account gets one pass per group. An existing moderation case on any other message in the group disables both guards for that sender. Cases marked `carrier_only` or `media_only` are excluded from both the prior-case guard check and repeat-offense escalation in every state.

- **Discussion replies.** The sender needs at least one clean message credit in the chat and must reply to a message by a different user or channel in the same chat. The target qualifies if it has a moderation case without `reply_discussion` or `active_member` in its reasons. A target with no case qualifies if a stored revision scored at least 4.
- **Active members.** The sender needs at least three clean message credits in the chat. The bot must either have no record of the sender joining or have first seen them at least 24 hours ago.

A message can earn a clean credit only from its first revision, when it arrives unedited. That revision must score below 2, contain no destinations, and have at least 20 characters after normalization and filtering to letters, numbers, `@` and `_`. Later edits do not remove an earned credit. A member can earn at most one credit per 10 minutes. Cases marked with either guard are excluded from repeat-offense escalation. Revisions whose action was capped are excluded from campaign-account counts.

## Admin cards

When `ADMIN_CHAT_ID` differs from the source group, the bot sends new moderation, shadow and audit cards
to that chat using Telegram's `sendRichMessage` with Rich Markdown. The main reason and total score appear
above a two-column table. Expand `審核內容` to read the message and any quote or reply preview, or
`判斷依據` to inspect the reasons. Both sections start collapsed when present.

If Telegram explicitly rejects the rich format, the bot retries in HTML in the same chat. A timeout or
uncertain delivery does not trigger an HTML resend. Cards sent to the source group and completion edits
to existing ordinary cards still use HTML. The format does not change buttons, permissions or decisions.

Individual review cards show the source group title and the member's display name or sending channel's title,
each alongside its numeric ID. If a name is unavailable, the card keeps the ID and shows `未知群組`, `未知成員`
or `未知頻道`. Check the IDs before acting. Names can change and never determine a button's target or permissions.

Group title links use the public group username when available. Otherwise they point to a known message in
the supergroup or, if none is available, to Telegram Web K. The signed-in account needs access. The title
link never includes an invitation or grants membership.

Cards show the sender's tenure and up to 10 reasons. To discourage accidental clicks, message excerpts
replace `@` with `＠` and `.` with `[.]`. The available actions depend on the case.

- `🔨 確認廣告`: ban, delete 48 h of messages, learn as admin-confirmed spam.
- `✅ 誤判放行`: restore permissions, withdraw what was learned, approve the member.
- `🗑 只刪除`: delete the message.
- `🔇 禁言 1 天`: mute for 1 day.
- On an automatic-ban card, `🔓 誤判解封`: unban, restore, withdraw what was learned, approve.

The source group's creator or an admin with ban rights can use these buttons. The [review group owner](overview.md)
can also undo a single user's ban on a valid audit card in the review group or unban one user from a join-rule
notice or appeal card. This exception excludes bulk unbans, Release on pending bans and all other moderation actions.

Stamped unban buttons on cards and pickers must match their source and the current ban in the bot's records.
The bot cannot detect manual changes it missed on Telegram. Unstamped buttons retain the usual source-group
moderator checks. If the bot cannot verify a button, the review group owner can check the current ban and send
`/unban <negative-group-ID> <positive-user-ID>` privately or in any group where the bot receives commands.

### Identifying a member with `/kick` in the source group

Reply with `/kick` to the member's own original message, even one sent before the bot joined.
For a known `@username` or `t.me/username`, the bot checks the account's current username.

The Bot API cannot look up a user ID from an unfamiliar username alone. A moderator with ban rights
can send `/kick @example_seller` from their own account in the source supergroup, specifying just one
username. Tap the button to open a private chat with the bot and choose the account in Telegram's
user picker. The list can include people outside the group and may omit some members.

The bot uses the selected ID to check membership and the current username. Check the source group
and target shown in the private chat. **Only confirming the selection permanently bans the member.**
Only the requester can use the picker request. It expires after five minutes or on restart and creates
no global username binding. Anonymous admins, ordinary members and review-group commands keep their
existing procedures.

### Permanent bans from the review group

**A cross-group `/kick` permanently bans the selected members.** Send a new text message
from the current owner's own account in the group configured by `ADMIN_CHAT_ID`. The bot rejects
anonymous, forwarded or edited commands and checks that the command is at most 60 seconds old.
Both the owner and the bot need live ban rights in the source supergroup. The source must be listed in
`ALLOWED_CHAT_IDS`, separate from the review group, outside the profile attribution test and running a
moderation mode other than `off`. The target must still be a human member without admin rights.

| How to send it | Example | Target |
|---|---|---|
| Send only a positive user ID | `/kick 42` | The sole eligible source group after a complete check |
| Specify the source group | `/kick -100111 42` | One negative source group ID followed by one positive user ID |
| Reply to the original A/B nomination card | `/kick A1 A3` or `/kick B2` | The exact labels on that card, including the capital letter |
| Reply to the original ordinary sweep card | `/kick 1 2` | The numbered rows on that page |
| Reply to an original single-member ad review card | `/kick` | The member in the current open or muted case. A confirmed ban completes the ad decision. |

Only the owner can use `/kick 42` in the review group. It never bans locally. If Telegram confirms that
either the bot or the owner lacks admin status or ban rights in a source group, the bot skips that group
without looking up the target there. This still allows a ban in the sole eligible group.

An API error, timeout or missing permission field does not prove a lack of ban rights. If the owner's
rights are unknown, a verified bot administrator can still rule out a group by confirming the target
is absent. **Multiple matches or unresolved groups mean no ban.** For each verified option, the bot lists the group name and
full two-ID command. Send the chosen command as a new message. A two-ID command checks only the named
group and never switches to another. The bot rechecks permissions and membership under lock before banning.

For replies, the bot uses the stored binding to the original card. Forwarded
cards and `/sweepstatus` reports cannot authorize a ban. A superseded ad case or a subsequent rejoin
invalidates the old card for that member.

For [sweeps](pattern-learner.md#member-sweep), the owner must also have initiated the batch. Separate
labels with spaces. The command acts only on the listed rows, regardless of checkmarks. Duplicate,
unknown, previously attempted or ineligible rows stop the whole request during validation. Once the
batch is accepted, the bot rechecks each member separately and records the outcome. Other pending
rows stay available. Check the source group's ban list before acting on an uncertain result.

After a confirmed ban the bot tries to delete up to 200 indexed messages from that member in the source
group over the last 48 hours. [Automatic teaching](#automatic-teaching-after-a-removal) follows the source
group's settings. Successful standalone commands with one or two IDs also mark pending sweep entries
as handled for that member's current stay in the same source group.

## Manual examples

Send commands from your own account in the private group designated by `ADMIN_CHAT_ID`. The bot checks the
current human owner, so control follows ownership transfers. Anonymous, forwarded or edited commands do not qualify.
Configure exactly one `SHARED_CONFIRMATION_GROUPS` pool of at least two groups listed in `ALLOWED_CHAT_IDS`,
excluding the review group. Samples belong to that review group and exact set of groups. Changing either selects
a different collection. Restoring the old settings reactivates its samples.

Use `/teachall` for samples and `/teachstatus` for emoji statuses. The bot recognizes a standalone URL,
@handle or invite link as a destination. Links embedded in a longer sample are not separately blacklisted.
The review group's Telegram menu also offers `/teachall_help`, `/teachall_list` and `/teachall_remove`.
These shortcuts use the same arguments and owner checks as the commands with spaces.

- Send text or a destination, such as `/teachall https://example.org/offer`.
  For a photo, video or audio file, start its caption with the command.
  Submit one attachment at a time, up to 8 MiB and, for audio and video, 120 seconds.
- Alternatively, post or forward one sample into the review group and reply with `/teachall`.
  Text or media on the command itself takes precedence over the reply. Protected content is rejected.
  A partial quote cannot select a sample. To submit only part of a post, paste that text after the command.
- Use `/teachall list [page] [keyword]` to list all matching samples, including older and automatic samples with only
  one use. The bot sends up to eight samples per message until the list is complete. Specify a page to receive only
  that page. Enter `/teachall remove <combined-id>` using the current number shown to withdraw that entire
  sample. Variants, prior bans and `GATE_BIO_DENYLIST` are unaffected.

Search saved text, URLs, bios and media captions with `/teachall list example.org` or
`/teachall list 2 example`. For a numeric keyword, specify the page first, as in `/teachall list 1 123`.
Search neither adds samples nor requests a score. For older records with fingerprints alone, try the
exact full text, URL or handle. Fragments may not match. There is no automatic backfill.

Only successfully recorded manual and automatic samples retain their original text locally. It may
include sensitive information. Attachments themselves are not stored. Only the current review group
owner can follow **私訊查看** from the list to read a saved original in their private chat with the bot,
even after the command is deleted. Removing the whole sample deletes its original. Unbanning removes
the corresponding automatic data for that source.

**Local matching.** The bot stores a blacklist fingerprint. An exact repeat can trigger a
permanent ban. With `ACCOUNT_SCAN` in `confirmed` or `enforce`, the bot permanently bans an eligible new member
without AI when the full bio and its nonempty set of destination fingerprints match a manual owner blacklist entry.
The bot trims outer whitespace and normalizes line endings and Unicode (NFC). A separately listed link or
handle can still match independently. Warnings and quoted references go to review.
A promotional post with other wording can match a single listed destination, including a link behind text.
The URL path, query and fragment matter. Listing a page does not block the whole domain.

Starting in v0.1.1, manually saving or explicitly resubmitting plain text with `/teachall`
can also flag a full bio without contact details. The text must clearly solicit business and match the
entire bio after the same normalization. This match **only requests review**. Older samples do not qualify
until resubmitted. Withdrawing the sample stops this check. A teaching score alone never enables it.
Ordinary text remains eligible for post matching.

**Scoring.** When enabled, [Gemini assesses the selected sample](decision-ai.md). Only a full repeat with a saved
score of at least `max(0.98, LLM_DELETE_THRESHOLD)` can trigger a permanent ban under this rule. The source group
must also qualify for `LLM_BAN_CHAT_IDS` with Gemini, `assist` and `enforce`. A missing or lower score allows review
only. A new submission can fill in a missing score. Otherwise a duplicate retains the first valid score.
This does not fine-tune Gemini.

**Existing samples.** Existing uses and scores remain in effect. Submitting the same material with
`/teachall` saves both uses in one transaction, adding any missing use. The bot reuses a valid score in
the same pool and requests a missing score only when assessment is enabled. Local blacklist matching
works without a decision API.

The bot counts each automatic source once per group and account, even when it supports both uses. The repeat
counter starts with this version and counts new manual submissions that duplicate all requested uses. Telegram
redelivery, filling in a score and adding a missing use do not count.
The list shows up to three related IDs. Each must match this entry directly, either by an active text
template or by the same format and destination set with at least 90% text fingerprint overlap. Related
entries keep separate IDs and can be withdrawn independently.

Similar wording or lightly modified media can prompt review only. Re-encoding or cropping may evade matching.
Existing moderation modes, exemptions and independent rules still apply.

### Short promotional templates

A distinctive pitch can match even when a visible destination changes. The normalized wording and the
position and type of every destination must match. A handle, private invite and web link are different
types. Generic wording and warnings can carry an `inactive-v1` fingerprint that cannot trigger template
matching. Older examples without a template still support exact matching.

A manual owner blacklist template or a manual teaching template scored at least 0.98 can prompt review.
A template alone never adds a new address to the blacklist or authorizes a ban. Only an eligible join bio
with a changed destination and a manual blacklist template can also qualify for a
[Gemini-backed ban](decision-ai.md). Posts and teaching-only matches do not qualify for this exception.
Independent rules still apply. Before a moderator bans from a profile review
card, the bot rechecks the bound sample and any bound status rule against the current profile. If the
review expires (`REVIEW_TIMEOUT`, 30 minutes by default), ordinary verification resumes.

### Emoji statuses

The review group owner can teach the custom emoji displayed next to a person's name. In the same review group,
send `/teachstatus 123456` with a user ID to look up their **current** status, or `/teachstatus emoji 123456789`
with the custom emoji ID to select a specific design. Use `/teachstatus list` for the entire list,
`/teachstatus list 2` for just the second page or `/teachstatus remove 7` to withdraw rule 7.
The menu shortcuts are `/teachstatus_emoji`, `/teachstatus_list` and `/teachstatus_remove`.
The rules use the same shared pool.

Each message shows up to eight rules. Previews use the emoji ID observed at removal or teaching time.
The bot requests the corresponding designs from Telegram without looking up the removed accounts again.
Older rules may lack an ID. Teaching the same known design again restores its preview and retains the
explicit rule number. A missing preview has no effect on matching. Some clients show a fallback emoji.

An explicit rule takes effect immediately. The bot also checks a member's status after a successful removal by
a named human moderator through Telegram or `/kick`. Three distinct removed accounts using the same emoji in
30 days qualify it for review. A repeat across groups counts once. The account being checked cannot count as
its own evidence. A genuine unban or a decision that an account is legitimate retracts its evidence.
The lookup sees the current status. It cannot reconstruct an earlier one. The bot skips removals older than
60 seconds and keeps only the latest observation per account in the pool.

With `ACCOUNT_SCAN` on in `confirmed` or `enforce`, an exact match on a non-exempt gated direct join can open
a review even with an empty bio. A missing, expired or unreadable status gives no signal. The bot does not
monitor later status changes. An emoji alone cannot trigger an automatic ban. Independent bio rules still apply.
An exact status can also form part of a [group-specific join rule](pattern-learner.md#exact-emoji-rules).
When the owner teaches an emoji, the bot also asks Telegram for its set. If available, a snapshot of other
designs in that set lets the bot add a note to an existing bio review. This note cannot trigger a review or ban.

**Owner-selected status and a bio contact.** The bot checks denylisted destinations, exact manual blacklist
matches and changed destinations on manual blacklist templates first. If the status exactly matches an
active `/teachstatus` rule and the bio shows a non-exempt URL or Telegram contact, the bot can request a
[separate Gemini assessment](decision-ai.md). The member's name plays no part. Automatically learned
statuses and other designs from the same set do not qualify.

A permanent ban under this rule requires both clear commercial solicitation detected locally
(including offers to pay for pictures) and a Gemini score of at least `max(0.7942142, LLM_DELETE_THRESHOLD)`.
The bot rechecks the profile and rule before banning. A contact alone, a lower score or a failed assessment
leaves the status match for review.

### Automatic teaching after a removal

With one [shared pool](#manual-examples), Gemini as the primary provider, `LLM_MODE=assist` and a source group
in `confirmed` or `enforce`, a successful removal by a named human moderator starts automatic teaching.
Both Telegram's native remove or ban action and an administrator's `/kick` against a current member qualify.
An authorized moderator's ban from a join profile review card also qualifies after Telegram confirms the
ban and the bot records both the ban and review outcome. The bot then applies the same Gemini checks.
Releasing the member or unbanning them in the source group withdraws their automatic contributions there.
Permanently banning someone who has already left or is under a temporary ban does not start a new assessment.
Member votes, anonymous commands, channel bans, voluntary departures and automatic bans cannot initiate this process.

The bot checks available posts by that person in **the source group** during the 48 hours preceding removal.
When a moderator replies to a source post with `/kick`, the bot prioritizes the selected version if it is still current and eligible.
For all qualifying removals, groups that enable [bio assessment](decision-ai.md)
include every available nonblank bio, even when no posts are available. Gemini assesses the full
original bio separately. Post assessments may also include the complete bio and fixed account signals.
A strong result for one item cannot validate another.
Neither a removal nor repeated posting alone establishes advertising. Every automatic teaching or blacklist
entry requires a valid primary Gemini verdict and the local checks below. A refusal, timeout, missing score
or exhausted budget adds nothing.

| Gemini score | Additional requirement | Result |
|---|---|---|
| At least `max(0.60, LLM_REVIEW_THRESHOLD)` | A post or bio matches a trusted owner's active text template with a changed destination. It has a real contact route and a clear offer or a request for images at a stated per-image rate. | Full text saved for teaching only, even at 0.98 or above |
| At least `max(0.85, LLM_REVIEW_THRESHOLD)` | A per-image solicitation in a bio with the original destination, a trusted owner match and no independent sales offer | Full bio saved for teaching only, even at 0.98 or above |
| At least `max(0.98, LLM_DELETE_THRESHOLD)` | Existing strong-evidence checks | Blacklist and teaching entries |
| At least `max(0.85, LLM_REVIEW_THRESHOLD)` and below 0.98 | A clear commercial offer and an actual contact or order destination, verified locally | Full example only, for review |
| At least `max(0.60, LLM_REVIEW_THRESHOLD)` and below 0.98 | Commercial evidence and a close match to a trusted owner example with the same destinations | Full example only, for review |
| Otherwise | — | No automatic entry |

The first two rows take priority. A trusted reference is a manual blacklist entry or a manual teaching
entry scored at least 0.98 in the same pool. A changed destination requires a new route for that template.
The bot skips a candidate if its supporting owner example changes during assessment. Removing that specific
example withdraws the dependent evidence. The original Gemini verdict remains available for audit, but
the effective score from either of these sources is capped at 0.979.

The ordinary 85% route works without an owner example. For the 60% same-destination route, a standalone
destination never qualifies. Text needs at least 15 distinct fingerprint fragments on
each side. At least 90% of the larger set must occur in both, with the same complete set of destinations.
Without a destination the text must also match exactly. Matching media requires identical content and caption.
Below 98%, an attachment also needs a caption with a clear offer and a destination.

The review-only routes save the full example for teaching only. None can add a blacklist entry, authorize a
ban on its own or serve as a trusted reference for another example. Removing the last qualifying owner
reference withdraws only the evidence that depended on it. Independently qualifying offers, stronger
sources and manually added examples retain their own effect.

If the bot saw an original text post without promotional terms or destinations and the author edited it
into an ad **1 to 60 seconds after posting**, the bot can mark that change on the accepted example.
Seeing only the edited version is insufficient. For identical or closely matching material in the same
pool, Gemini can use the earlier edit as context in later removal assessments.
The marker alone cannot trigger a penalty. Withdrawing the source removes its marker. Another source
can still support the same observation.

For example, if a member posts a sales pitch followed by a greeting, removing that member can teach the pitch
without teaching the greeting. The bot can compare a confirmed destination when someone else joins.
[Emoji status evidence](#emoji-statuses) keeps its own review threshold. The profile lookup observes
the current bio and status, not earlier versions.

For posts, the bot skips protected content, forwarded material, quotations and commands. Gemini receives
the [full bio](privacy.md#profile-and-media-checks), including links. Before storing any example,
the bot still checks the original bio locally for commercial evidence and exclusions. A product label,
invitation or link alone cannot create a sample, even with a high score. A bio with multiple contacts can
qualify as a whole. Outside the first two rows, a bio with an external link also needs a clear offer
and an explicit referral to a destination. A strong verdict can then add the full bio fingerprint to
both lists. The external URL never
becomes a standalone rule. Only a strong verdict and a single unambiguous Telegram destination
that passes the existing join-time offer checks can produce a separate destination entry.

The `kick_teaching` log span identifies the job, removal type and available inputs. Within it, `kick_assessment`
identifies the kind and sequence of a candidate. A started assessment can use a cached verdict. Look for
`decision judge verdict` for a new provider result, `decision judge cache hit` for reuse, and
`kick teaching result` for the storage outcome. A skipped candidate has a reason. These diagnostics omit
message bodies, profile text and contact addresses.

The removal must arrive within 60 seconds. At most four assessments of removed accounts run concurrently,
each with a 120-second deadline from removal. After the selected post and bio, likely ads take priority.
Capacity, shared daily budget, missing media or a restart may leave some items unprocessed.
These limits never cause a default ad verdict.

Automatic entries appear in `/teachall list`. Unbanning the account
in the source group withdraws its automatic contributions there, including pending assessments. Independent
support from other removals and owner-submitted entries remains. A quick unban that is part of Telegram's
native kick operation counts as a kick. If the person is already marked as having left, an authorized
moderator can still use `/unban` in the source group to retract an active job or retained evidence from
that group. Status votes recorded before source tracking cannot identify the group on their own.
Withdrawing a sample does not undo actions already taken against others.
See [privacy and retention](privacy.md) for limits on available history.

### Host maintenance and manual nominations

`zeta-gate maintain` reads one JSON request of at most 1 MiB from standard input on the host. It starts
no poller. These operations have no chat command or HTTP endpoint. All except `join_names`,
`emoji_observations` and `avatar_backfill` require one configured review pool.

**Backfill join emoji observations.** Send `{"operation":"emoji_observations"}` for a read-only preview.
It checks retained direct joins from the last 30 days against their original verification sessions.
The saved name can establish the emoji sequence or its absence. A status requires an exact rule still
active for the group and a matching review card decided by a human admin within the session deadline.
A missing card leaves the status unknown. The bot never substitutes today's profile.

To fill missing fields, repeat the operation with `"apply":true` and the preview's exact `cutoff`,
`expected` and `fingerprint`. If the batch changes, preview again. This operation records observations
only. It creates no decisions, rule hits or bans.

**Backfill avatar styles.** With the [local model](configuration.md#local-avatar-style) installed,
send `{"operation":"avatar_backfill"}` to count up to 1,024 eligible records without contacting Telegram.
Send `{"operation":"avatar_backfill","apply":true}` to check each current photo against the recorded
identifier's group-specific HMAC before downloading a thumbnail. Changed, missing or unverifiable
photos contribute nothing. A Telegram rate limit stops the run. Check `retry_after` before running again.

**Historical join names.** After upgrading, send `{"operation":"join_names"}` for a read-only inventory.
It considers up to 30 days of retained direct joins in eligible groups and matches a unique verification
session from the same membership. It includes normal controls as well as failed sessions. The report contains
aggregate counts only. Outcome groups may overlap. A failed verification does not label an account as spam.
Inspect the counts and take a consistent backup before applying. Submit the same operation with `"apply":true`
and the exact `cutoff`, `expected` and `fingerprint` fields from the preview. A changed batch is rejected.
Only missing `join_name_kind` values are filled. No photo, bio, rule hit, verdict or ban is created. Repeat
the inventory with the same cutoff to verify that no eligible row remains. On preview, `stored_replay`
evaluates the currently stored observations over the configured learner window and shows proposal counts.
It does not publish rules or advance the scheduled checks. Compare it before and after the update.

**Restoring originals.** Send `{"operation":"originals"}` for a read-only inventory. To preview
specific originals, supply one request like this through standard input.

```json
{"operation":"originals","originals":[[7,"example"],[8,"💡 example.org",[[3,11]]]],"apply":false}
```

Each entry starts with the original manual command ID, distinct from the combined sample ID.
Optional visible URL ranges use UTF-16 `[offset,length]`. Preview leaves older databases unchanged.
Only explicit `"apply":true` after upgrade can store supplied content that matches the original command
and local fingerprints. Supply the actual text. A match verifies normalized content, not every byte of
the original spelling. Restoration supports manual text with visible links and complete external HTTP(S)
URLs. It cannot reconstruct hidden targets from their labels, Telegram aliases, attachments or missing
automatic sources. Fingerprints alone cannot recover missing text.

The response includes `counts`, `unmatched` and `rows` with `id`, `command_id` and `status`.
Statuses are `already` (stored), `verified` (eligible), `updated` (restored), `missing` (input needed),
`mismatch` (verification failed) and `unsupported` (missing automatic source or key, attachment or
other unverifiable content).

- `templates` previews historical owner examples by default. Applying a backfill requires the original
  command and text to match the stored fingerprints and metadata. It adds only the template fingerprint,
  which can be inactive, and preserves IDs, scores and exact-match behavior.
- `profile_score` checks a supplied bio against the recorded review and current ban before requesting a
  Gemini score. It cannot teach a sample or take action against a member.
- `profile_teach` previews a one-time import of a qualifying changed-link bio. It checks the original
  review, current Telegram ban, owner example and exact unexpired Gemini cache entry. It never calls
  Gemini. Explicitly applying the import adds only a review example with the original event time.
  A superseded case, release, rejoin or previously processed event blocks the import.
- `nominate` sends a private review card for up to 12 ordinary members in one source group. A and B are
  manual priority labels. Nobody is preselected. Only the initiating review group owner with current
  source moderation rights can act on the bound card. New [sweep cards](pattern-learner.md#member-sweep)
  remain open until decided. The owner can skip the card, select members for a 60-second removal or a
  permanent ban, or [reply with `/kick`](#permanent-bans-from-the-review-group) for a permanent ban.
  The bot rechecks permissions, membership and protections before acting. It skips administrators,
  members undergoing verification, approved or previously
  cleared members, prior verification passers, veterans and members with at least three clean messages.
  A stale card or a changed membership cannot authorize action.

## Learning

[Local feedback](pattern-learner.md#local-feedback) can open a standard message review or a gated
profile review and can break ties in a sweep. Only the separate [learned name pattern check](pattern-learner.md#learned-name-patterns)
can automatically ban a direct joiner based on this feedback. A pending message match
adds no points or prior offense. On a profile card the bot rechecks the original pair and member
before carrying out a moderator's ban. The normal release option remains available.

On a feedback-only message card, Confirm, Delete, Mute and a reply with `/kick` require a fresh
check of membership, the bound revision, current protections and the group's supporting examples.
The bot uses the original text verdict without another model call. A superseded revision, rejoin,
pause, lost support or a case at least 30 days old prevents these actions on the old card.

For an ambiguous join-rule ban, a [feedback receipt](privacy.md) must refer to the same pending
join. A confirmed human ban on the original card or a verified native Telegram release can qualify.
If a moderator selects Release on the card while the bot still owns the verification mute, the bot
links the permission restore to that membership episode. Only a successful restore that permits
posting can supply release evidence. A pending request, failed restore or subsequent rejoin cannot.
The receipt grants no verification pass and adds no rule hit. Failure to store it does not undo
the moderator's action.

Outside the automatic teaching path above, labelled spam contributes destinations and message fingerprints
to two per-group registries.

| Event | Label |
|---|---|
| `🔨 確認廣告` or `/kick` on a single-member ad review card, or `/kick` by a named admin in the source group | Confirmed |
| An admin bans the user in Telegram's own interface (moderation on) | Provisional admin vote |
| `/kick` by a member or an anonymous admin, or an automatic ban eligible for learning | Provisional |

An entry becomes confirmed after one explicit admin confirmation, or after votes from two different admins. Members and automatic bans can only add provisional entries, which raise the score but never unlock the ban tier. Release, undo and `/unban` withdraw the labels of that case, and entries that lose their support are dropped or downgraded. Handles of known group members are never learned as spam destinations. Provisional entries expire 7 days after creation; confirmed entries expire 30 days after their last hit.

## Learned join rules

At a gated direct join, the bot counts the arrival in the raid windows. Admins, members added by admins, approved
members, Veterans, members with at least three clean messages, and prior direct verification passers in the same
group are exempt from join rules. With `JOIN_RULES=auto`, `LEARNER_MODE=on`, and a separate admin chat configured,
Enforce and Confirmed groups can permanently ban matching joiners before creating a verification session or posting a
prompt while the learner is running. When enforcement is unavailable, including when the admin chat is the source
group, hits are observational. The 10% holdout is assigned by group and account and shared by all rules. Held-out
joiners continue through the ordinary gate. Every matching active rule records the holdout against that session.
Would-be matches in Shadow and Off groups continue through the ordinary gate.

[Exact emoji rules](pattern-learner.md#exact-emoji-rules) use only their source group's evidence and
cannot be approved early. Before a ban the bot excludes the joiner from the evidence and checks that
the rule still qualifies. It verifies its ban rights, the member's mute and identity, and any required
exact status with Telegram. If a check fails or times out, the bot skips that rule ban.

A holdout that passes verification without human approval moves the matching rules back to shadow and alerts the
admin chat. A rule can resume within the review window when a human moderator has removed each holdout in the same
group within 24 hours of passing and the rule still passes its activation checks for support and zero control hits.
The bot suspends the rule when an unconfirmed review expires or when the last deadline passes without reactivation.
A later human release, suspension or disable ends the review. An administrator can also start a fresh shadow period
from `/learned`.

Automatic activation requires 30 distinct mature passers for pooled rules and the
[group-specific minimum](pattern-learner.md#activity-based-thresholds) for exact emoji rules. Each qualifying
pass must be at least 24 hours old, with no session risk flags and known values for all rule traits.
Any matching control vetoes activation, including
early approval. The floor excludes trusted-member observations, passes less than 24 hours old, and passes with risk
flags. Controls come from groups with learning enabled and moderation set to a mode other than Off. An account
removed by a human moderator or used as positive join-rule evidence in any group during the last 30 days is excluded
from controls across all groups for ordinary rules. A removal elsewhere cannot hide a local control
match for an exact emoji rule.

The bot mutes an ordinary joiner before applying join rules. During a raid it first mutes the joiner only when a
rule needs a bounded profile lookup, which may take up to 1.5 seconds. The permanent rule ban takes precedence
over the 60-second raid removal. A raid-time permanent ban counts toward the rule's separate ceiling of 50 distinct
accounts by default across all groups in the last 60 minutes. The ban that reaches the ceiling suspends that rule
and alerts the admin chat. Later matches of that rule follow the ordinary 60-second raid removal. Raid-time bans
are excluded from the ordinary spike breaker.
If the temporary removal fails, the bot applies or keeps the verification mute and saves a pending direct session
without sending a prompt. The raid sweep retries removal. If raid mode ends first, the session can expire without a
strike. A refused mute still leaves a pending session for retry. The raid start and end cards both go to the
configured admin chat, including when it is the raid group. The end card lists up to ten rules with the count of
permanent bans each made during that raid, one bulk-unban button scoped to that raid per listed rule, and the
number of additional rules. An open manual raid with rule bans gets an interim card after 24 hours and every
24 hours thereafter. Both cards can lift bans still attributed to that raid, including bans made more than
24 hours ago. The ordinary `/learned` buttons and private appeals remain available.

Rule bans apply only when Telegram's join update reaches the bot first. A join the bot first learns of from the
join service message gets the ordinary gate instead of a rule ban.

The bot applies the verification mute before a permanent rule ban, including during a raid. If it
cannot apply the mute, it skips the rule ban. It saves a pending ban in SQLite before asking Telegram
to apply it. A false result or a Telegram 400 or 403 response clears the record and resumes ordinary gate or
raid handling. An ambiguous result, including a timeout, 429 rate limit, server error or malformed response,
leaves the verification mute in place. The bot opens no verification or raid-removal session for that join
and sends no gate prompt. If Telegram accepts a ban but local recording fails, the bot tries to roll back the ban.
A transport failure or a 5xx response during rollback leaves an open review and the sweep sends a review card.
A definite rollback refusal sends the existing rollback alert.

The sweep delivers an ambiguous-ban review card to the separate `ADMIN_CHAT_ID`, including during a raid and
after restart. Only card delivery is retried, starting at 60 seconds and doubling up to one hour. The sweep
waits longer if Telegram requests a longer delay. It may look up missing names for display but never changes
membership or permissions during delivery. A lost
delivery acknowledgement can produce duplicate cards. They share one review, and a click on an already
handled card returns an “Already handled” notification.
Changing `ADMIN_CHAT_ID` makes cards already delivered to the old chat inactive. Resolve affected reviews with
`/unban` or `/kick` in the source group, or use Telegram's native moderation controls.

The card's **Ban** and **Release** buttons require current ban rights in the source group. Ban makes one permanent
ban request and records a confirmed ban under the clicking administrator. It does not count as a rule ban.
An uncertain or refused request leaves the review available for the administrator to decide again. If Telegram
accepts the ban and local recording fails, use `/unban` in the group to undo it. Release checks live membership,
lifts a confirmed permanent ban or queues restoration of a verification mute the bot still owns, suspends the
matching rules for their current observation periods, and grants the group-wide 24-hour join-rule exemption.

An open review stays actionable after a departure and has no time limit. A qualifying native release or an
independent ban can settle it. A processed, strictly newer join retires the older review, including for admin
invites and admitted join requests. A higher Telegram update ID breaks a tie in the join timestamp when the open
review has its originating update ID. A new direct join follows ordinary gate and rule handling and carries forward
saved permissions only if the returning member still has the verification mute. While an older review is open,
an equal or older direct join makes no Telegram call. For an unrecorded ban after a review closes, a group
administrator can use `/unban <id>` or lift it in Telegram.

During join handling, a successful rule ban removes the join service message. Confirmed rule bans count toward
the raid summary if their raid is still active. The bot sends individual notices for rule bans outside raids.
A rate-limited notice is retried once after Telegram's retry delay. A raid's bulk-unban button only suspends a rule if
that raid still has a recorded or pending ban attributable to the rule.
The individual unban buttons on notices and appeals use the [single-user permissions](#admin-cards) above.
The current ban must belong to that rule. The notice and the rule's `/learned`
entry also offer bulk unban to admin-chat administrators. Bulk unban suspends the rule and considers its current
bans and pending ban requests from the previous 24 hours.
The bot checks the administrator's ban rights once per source group during the batch. The kept count includes
independent moderator bans and bans the administrator
lacks permission to lift. The result reports permission lookup failures separately and leaves those bans in place.
The bot retains the ban hit while the account still has a ban record and keeps the notice record for as long as
the hit exists, so the individual unban button remains usable after the ordinary history window.

A member released from a rule ban gets a 24-hour exemption from all join rules in that group. When several active
rules match a ban, the bot records one ban hit and records shadow hits for the other matching rules. A successful
unban, admin approval from the gate prompt, or a human legitimate or undo moderation decision suspends matching
shadow or active rules across groups. Human approval of a held-out joiner, including a native release, suspends
all matching rules immediately. Only a human with current restrict rights can pass a pending verification by lifting
the mute in Telegram; when another admin bot or an anonymous admin lifts it, the bot mutes the joiner again and
verification continues. If the bot never received a join request, for example because the update was lost, and an
admin approves it, the join service message can still start the gate for that member; the member is released by
passing Cap or by an admin's release button on the prompt. A native unban can suspend the rules tied to the current rule ban, including when
an admin bot or an anonymous admin lifts it. For other native unbans, suspension requires a human with current
ban rights. Hits from before a rule's current shadow period are ignored. When the same human bans and unbans an
account within five seconds, the bot treats the pair as a kick and keeps the moderator-removal evidence.
See [Pattern learner](pattern-learner.md#join-rules) for activation thresholds and automatic safeguards.

An account with a current join-rule ban or pending ban request from the previous 30 days can message the bot
privately to appeal. For an open review, the bot sends an appeal card only when Telegram reports the member's
live status as `kicked` with `until_date = 0`.
A private `/start` without a payload also initiates an appeal. The bot sends one card per current rule ban for each
account and group, with a limit of one new card per account per 24 hours across groups. The card shows the account,
group and rule criteria. Anyone authorized to unban that user can lift the ban from the card.
Release clears its appeal so a later ban can be appealed under the same rate limit. The bot replies in the account's
Telegram language or the source group's default if Telegram did not supply a language.

The bot's description explains the appeal route. Add the same line to your group description so someone who was
blocked can find it: “If you were blocked from joining by mistake, send me a message explaining what happened and
I'll pass it on to the group admins.” Link to the bot when placing the line in the group description.

## Warnings and quoted reports

Groups that fight spam talk about spam. A message that warns about ads without its own call to action, or that quotes a campaign to report it, is capped at a score of 6.9 (`訊息包含警示語境`). For a young sender such a message goes to Review at most, it never reaches an automatic tier, and the decision AI cannot change its tier. Quoted text is never scored as the sender's own words.

## Measured on the test corpus

`tests/fixtures/spam_corpus.jsonl` holds 281 items: 113 ads (campaign variants, other ads, prompt-injection ads, edit bait and 3 real samples), 148 hard negatives (warnings about ads, quoted reports, on-topic talk about prices, keys and quotas, recommendations of official bots, chit-chat) and 20 unlabelled gray items. Every item is scored as a message from a New sender.

| Registry | Ads: none / review / delete / ban | Hard negatives: none / review / delete / ban |
|---|---|---|
| Empty (first sight) | 17 / 43 / 53 / 0 | not asserted |
| Confirmed, seeded from the corpus ads | 1 / 4 / 0 / 108 | 137 / 11 / 0 / 0 |

Of the 148 hard negatives, 11 reach Review and zero reach an automatic tier. The confirmed row uses a registry seeded from the same ads it scores. The empty-registry row measures first-sight behaviour. Run the corpus tests with `cargo test --test spam_gate --test moderation_gate -- --nocapture`.

## Profile invitations

When a young member posts a standalone profile invitation marked with repeated left arrows, the bot requests their Telegram profile. The bot sends the invitation for review if a separate admin chat is configured. The profile request has a 750 ms deadline, with at most two concurrent requests and eight starts per minute.

Only the admin card shows an unambiguous Telegram handle from the bio or linked personal channel. The revision stores Premium status, whether the bio has a destination when known, and a digest of the displayed handle. To learn that handle, choose the action that names it on the card. The destination label belongs to the case and can be retracted through the usual reversal path.

## First-message product questions

If both Telegram checks report an invalid message ID for a previously observed source, the private card reports loss of access and requires a moderator's decision. This result cannot trigger an automatic kick, even when automatic removal is enabled. An empty-reaction error alone provides no deletion evidence.

The rule uses the bot's observations in this group. A member without a recorded join can qualify when first seen around the time of the post, even if they actually joined long ago. A missing message does not identify who removed it. Only configure an admin destination whose membership you trust with protected copies.

Set `PROBE_DELETE_CHAT_IDS` to the supergroups participating in this rule and configure a private admin destination. The default empty list disables it. In confirmed or enforce mode, a qualifying new member's first product question with a trailing emoji cluster is checked after 90 seconds. An edit, another post, a departure or a rejoin cancels the check.

Start with `PROBE_DELETE_ACTION=review` and `PROBE_DELETE_METHOD=verify` in the test group. Verification compares an empty reaction request with a silent protected copy to the admin chat, then deletes the copy. A surviving message gets a low-priority Kick/Allow card. A missing source gets a Kick review card. Ambiguous results authorize no action. After live verification, select `reaction` or `copy`. Enable `kick` only after assessing false positives. A kick uses a 60-second Telegram ban. Telegram removes the member's message history in a supergroup. The rule does not learn an advertising label or change the normal rejoin gate.
