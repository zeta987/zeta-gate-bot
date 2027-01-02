# Pattern learner

English · [正體中文](zh-TW/pattern-learner.md) · [README](../README.md)

The learner collects examples from admin decisions. Confirming an ad supplies a positive example.
Where [automatic teaching](moderation.md#automatic-teaching-after-a-removal) applies, replying to a source post with `/kick` goes
through Gemini instead of directly supplying a positive example. Elsewhere a reply `/kick` positive is used
only while the sender remains banned in the source group. If a message has ever been marked normal, undone
or marked not an ad, every positive example for that message is excluded. The learner also backfills examples
from eligible existing cases with retained flagged text.

When configured, the learner asks OpenAI's `gpt-6-luna` for up to five literal rules. A rule is either a single word or a template of two or three ordered tokens. Each proposal must match confirmed ads from enough distinct senders, and it must pass both the local negative examples and the fixed corpus. A scheduled run skips the API call when there are no new positive examples since the last successful run.

- `/digest` runs the learner once and replies with diagnostics. In the digest, tick the proposals you want or select all. Use **查看樣本** to page through matching excerpts one at a time in the same message, then apply or reject the selected proposals.
- `/learned` sends the entire list automatically, with up to five rules per message. Each message has its own controls. Global message rules show their state, shadow and active hit counts, review card count, confirmed-ad count and not-an-ad count. Administrators can disable individual rules, or pause and resume shadow matching and review submission.
- Use these two commands as a named administrator or creator in `ADMIN_CHAT_ID`. If the admin chat is a group, include its ID in `ALLOWED_CHAT_IDS`.

An applied rule starts in shadow mode, for 72 hours by default. Periodic pruning rechecks the local negative examples and the fixed-corpus hard negatives, and any hit suspends the rule. A rule is also suspended when a message it matched during shadow mode is cleared, undone, unbanned or marked not an ad. If at least three of its hits come from approved or veteran members and none of those was confirmed as an ad, the rule stays in shadow mode. In that case `/learned` shows "常見於一般成員，未自動啟用". Only a rule that passes all these checks becomes active. An active rule expires after 30 consecutive days without a hit confirmed as an ad.

When standard moderation has already taken action on a message, learned rules only record their hits. When standard moderation took no action, a hit from an active rule can send a separate learner review card to the admin chat. A hit on a newer revision of the same message updates the existing card. Each source chat can receive up to 10 cards per hour by default. In the following cases, active-rule hits are only recorded:
- the learner is paused or off;
- moderation is off for the source chat;
- the sender is an approved or veteran member;
- the message has warning context;
- the message is sent as a channel.

Only the creator, or an administrator with ban permission, in the **source group** can act on a review card. Pressing 確認廣告 bans the sender, creates a confirmed case, purges recent messages and learns the ad's indicators. Pressing 不是廣告 suspends the rules that matched the message and keeps a negative example for 30 days. A review card expires 48 hours after its last hit, and its buttons are removed.

| Name | Default | Meaning |
|---|---|---|
| `LEARNER_MODE` | `off` | `off` or `on`. With `on` and `JOIN_RULES` enabled, local capture and join-rule mining work without `OPENAI_API_KEY`. AI phrase and feature proposals require `ADMIN_CHAT_ID` and `OPENAI_API_KEY`. |
| `LEARNER_INTERVAL_HOURS` | `6` | Hours between scheduled runs. The last scheduled run time survives restarts. |
| `LEARNER_SHADOW_HOURS` | `72` | Hours of shadow observation before a literal rule is eligible for automatic activation. |
| `LEARNER_MIN_SENDERS` | `3` | Minimum number of distinct senders whose confirmed ads a proposal must match. |
| `LEARNER_LOOKBACK_DAYS` | `14` | Example lookback window for proposals, from 1 to 30 days. |
| `LEARNER_DAILY_CALLS` | `8` | Learner calls per UTC day, including retries. `0` or less disables calls. |
| `LEARNER_CARDS_PER_HOUR` | `10` | Hourly limit per source chat for the separate learner review cards above. Counts survive restarts. `0` or less stops new cards of that type. |
| `LEARNER_PROFILE_LOOKUPS_PER_HOUR` | `180` | Shared hourly limit for join-time and other background member profile lookups. `0` disables lookups. |
| `LEARNER_TRUSTED_SAMPLE_PER_DAY` | `120` | Shared UTC-day limit across groups for trusted samples, name-review controls and [current-member controls](#current-member-controls). Explicit settings such as `30` override the default. `0` disables all three. |
| `LEARNER_NEW_ACCOUNT_ID_CUTOFF` | `8000000000` | Positive integer cutoff used to derive the new-account feature at mining time. Telegram user IDs at or above the cutoff match. |
| `JOIN_RULES` | `auto` | `auto` allows rules to activate. While the learner is running, an active rule can ban in an Enforce or Confirmed group whose configured admin chat differs from the source group. `shadow` records would-be hits and refuses activation. `off` disables join rules. Local mining, join-time profile collection and enforcement require `LEARNER_MODE=on`. |
| `LEARNER_PROFILE_SIGNALS` | `on` | Records strong profile signals for `/learned`. Also enables local profile feedback in join reviews and sweep ordering. Message feedback works independently. |
| `LEARNER_TIMEOUT_MS` | `120000` | Deadline per learner call in milliseconds, clamped to 1–300000. |

**Privacy.**
- Pending review excerpts and revision snapshots are stored in the database, and the excerpts are shown in the admin chat. On expiry, both the text and the snapshots are cleared from the review records.
- The normalised text of messages marked not an ad is kept for 30 days for local checks.
- Once a case is confirmed, its revision data follows the standard case retention period.
- OpenAI phrase proposals use eligible positive examples and fixed corpus samples. Text from cases
  opened solely by local feedback stays out of those requests, even after confirmation or backfill.
- The learner and the decision AI have separate budgets and settings.

The kicked-account section in the learner digest uses episode timestamps and outcomes, plus only flags,
coarse buckets and chat-keyed HMACs for profile and message features. Episode data expires after 30 days,
measured from the latest leave, outcome or reversal, or from the last activity for active episodes.
Background `getChat` and `getUserProfilePhotos` (limit 1) lookups collect learner evidence in chats with moderation
and the learner enabled. Admins and channel senders are excluded. Seven events can trigger a lookup.

- **Direct gated join.** The learner queues a lookup for the joiner's avatar, bio and personal channel. During a raid, ordinary background collection samples joiners whose Telegram user ID is divisible by five, up to 12 per chat in any 60-second period, including across restarts. A join that already matches the identity traits of an enforceable active rule can wait up to 1.5 seconds for its profile through the same lookup worker. Later results can record shadow hits.
- **Recent observed join.** A first post or a profile pointer within seven days of an observed join can trigger a lookup for an unapproved member with fewer than three clean messages.
- **Silent member's first post.** The first observed post in an episode can trigger a lookup for an unapproved member with zero clean messages, regardless of join time. The member must have had no profile lookup in that chat in the previous 30 days.
- **Outcome.** An unreversed positive outcome can trigger a one-time lookup for its episode, including episodes without an observed join. It uses the existing 24-hour member cooldown.
- **Trusted daily sample.** Once per UTC day the learner samples approved members, Veterans, or members with at least three clean messages. They must have posted in the last 14 days and had no profile lookup in the last 30 days. The lookup records the same identity flags used for other members. The sample counts only in the trusted group.

- **Additional name-review controls.** At startup and hourly, the worker checks for groups that already have
  enough moderator removals for a name pattern but lack controls.
  A first-post lookup alone permits one follow-up after 24 hours. Other ordinary lookups and
  earlier follow-ups keep their 30-day cooldown. Telegram must confirm current membership and a non-admin,
  non-bot account. A partial profile never fills a slot in the control group.

- **[Current-member controls](#current-member-controls).** A separate check looks for missing observations
  even when no name pattern needs more controls.

All seven share the hourly limit, per-call timeout, 429 pause, and bounded queue. Join-time lookups have the highest
priority, followed by ordinary jobs, trusted samples and then both follow-ups. When sampling is enabled at an hourly rate of two
or more, its reserve is one sixth of the hourly allowance rounded down and capped by the daily sample limit, with
a minimum of one slot. Sample requests expire at UTC midnight. A sample interrupted by a Telegram pause
without a usable observation releases its claim.

At rates of three or more, first-post, profile-pointer, and outcome lookups have an exclusive floor of one sixth of
the hourly rate, rounded down to a minimum of one slot. Join-time lookups can use only the remainder after this
floor and the sampling reserve in each rolling hour. Ordinary lookups can also use any unused join capacity.
With sampling enabled, rates of 1, 2, 3, and 6 give join lookups 1, 1, 1, and 4 slots respectively. Rates below
three have no exclusive learning floor. When the join share or the shared non-sample allowance is exhausted, the
worker drops waiting join lookups and their profile traits remain unknown. If the queue fills with joins, new
ordinary jobs and trusted samples can replace them. Neither follow-up displaces a join. The learner reports
a separate cumulative join-drop count in debug logs.

Join-time snapshots and attempts are stored separately from ordinary profile results and cooldowns. An outcome,
first post, profile pointer, trusted sample, or verification-page refresh can still collect updated profile traits.
`/digest` reports ordinary and sample attempts by trigger over the last 24 hours, today's combined sample attempts,
and 30-day join-time profile coverage. Only a full join-time lookup contributes to the coverage numerator, and
historical direct gates contribute to its denominator. Budget drops affect coverage and leave the queue-full count
for actual queue overflows.
The lookup keeps flags, buckets, classifications, status rule numbers and chat-keyed HMACs.
See [privacy and retention](privacy.md) for expiry times.
Raw profile text and identifiers are discarded, and individual lookup results are never sent to OpenAI.

Feature rules combine two or three of 20 episode predicates. Every rule requires at least one anchor, such as a
profile destination, a shared avatar, or a profile pointer. Premium, name style or script, and other profile
modifiers always require an anchor. The new-account modifier uses the configured Telegram user ID cutoff at mining
time as a proxy for account age. An edit within 60 seconds, a first post within 10 minutes, and an emoji-tail probe
count only for members who are neither Veterans nor approved and have zero clean messages.

The learner pools moderated chats. An account that passes verification or is released by an admin can supply a
passer control after 24 hours if it has no observed posts in that membership episode. The account must stay free
of adverse flags and moderation activity in that group from the pass through the time the control is used. A flag
cleared as legitimate is allowed on its own. Positive evidence from that account in any served group in the last
30 days excludes it from the passer group. Existing baseline and trusted controls take precedence and keep their
ordinary profile traits.

The learner uses a 30-day window for passer and trusted controls. For each conjunction, an account contributes
once through its latest episode in those controls with known values for every predicate in the conjunction.

The learner preserves the existing chat and account keys, timestamps, and a risk flag as pass evidence for 30 days
after a pass. If it cannot update that history during pruning, it keeps the sessions still needed for controls
and retries on a later pruning pass.

A proposal needs at least five positive accounts over two or more days, 20 known baseline episodes, five known
accounts across the trusted and passer controls, zero hits in either control, a baseline hit rate below 2%, and
Laplace-smoothed lift of at least 3. Passers contribute only to the trusted-style minimum and veto. The baseline and
lift calculations are unchanged. The digest always shows control totals and join-time profile coverage. It shows the
separate evidence summary when at least one evidence count is nonzero. `/digest` also reports how many combinations
passed each gate. OpenAI receives only predicate definitions
and aggregate counts for feature proposals. Names, user IDs, message text, bios and HMACs stay out of that request.

Approved feature rules stay in shadow after the shadow observation period. They record episode hits,
including trusted hits, and never open review cards. A later legit, undo, unban or not-an-ad outcome for a
member the rule hit suspends it. `/learned` shows the hit and outcome counts and allows admins to disable
the rule.

The feature digest reports four evidence groups separately. A moderator removal counts after a verified action against a current member. Repeated verification rejections require at least two distinct, session-bound attempts rejected during direct membership verification. Service outages, expired tokens, review requests and duplicate submissions contribute no evidence to that group. Historical attempt totals cannot reconstruct individual verdicts.

A qualifying unstarted timeout counts in its own group from the first strike. The direct-join prompt must arrive within five seconds, verification must stay healthy throughout the window, and the chat must stay out of raid mode. The member must reach the deadline without opening the bot conversation or the verification page. The digest can use that evidence for up to 30 days even after the strike is too old to count toward a ban. A later admission or legitimate reversal excludes the earlier verification evidence for that member in the group. Each evidence group independently meets its account, day, lift and control thresholds before it supports a shadow feature proposal.

Raid joiners are a separate evidence group in `/digest`. The group includes gated joiners enrolled during raid mode and in-flight direct joiners removed before they started verification. The same exclusions and independent support thresholds as for unstarted timeouts apply. The learner classifies these as raid evidence. The sampled join-time lookups share the hourly profile budget and do not change raid removals or other enforcement.

The evidence table distinguishes a provider's explicit invalid-solution response (`provider_solution`) from a terminal rejection by the configured gate policy after successful proof validation (`gate_policy`). Applying a newly generated proposal rechecks current support and controls before creating the shadow rule.

`/learned` also counts episodes where background profile capture found a confirmed registry destination in a
bio or personal channel after applying member exemptions, or found the same avatar HMAC in at least two
other unreversed positive episodes in the same chat. These signals only contribute to counters.

## Local feedback

With `LEARNER_MODE=on`, each allowed Confirmed or Enforce group with a separate `ADMIN_CHAT_ID`
can learn from its own last 30 days of decisions. Profile attribution test chats are excluded.
This runs locally without `OPENAI_API_KEY` or extra model calls. OpenAI phrase and feature proposals
remain separate. Message matches and profile pairs can request review. Profile weights can break
sweep ties. [Learned name patterns](#learned-name-patterns) can ban a direct joiner.
[Active join rules](#join-rules) retain their own enforcement checks.

Send **`/learned feedback [page]`** as a named admin in the review chat. Page 1 is the default.
Each page covers one source group you also administer. The reply is visible in the review chat.
It shows account totals, nonzero weights, qualifying pairs as space permits, name pattern statistics,
the message rule count and Gemini example counts. Name statistics count eligible removals, controls and
banned accounts without showing names. Pausing stops new feedback reviews, name bans and tie-breaking.
The report remains available.

### Learned name patterns

With `LEARNER_PROFILE_SIGNALS=on` and `JOIN_RULES=auto`, the gate checks new direct joins that require
verification. It learns recurring display-name fragments and structures without a fixed word list. On demand,
it recomputes matches in memory from retained decisions over the last 30 days. Old and new moderator
removals count only when they can be tied to the same direct join in this group. Automatic bans do not
add support. Reversals and unbans withdraw support.

| Match | Minimum distinct accounts removed | Minimum distinct full names | Minimum UTC dates |
|---|---:|---:|---:|
| Shared normalized fragment and its position in the name | 5 | 3 | 2 |
| Same script, word-length buckets and capitalization pattern, username presence, photo count bucket and bio flags | 10 | 5 | 3 |

Both checks need at least 20 distinct eligible name controls, including 5 trusted members. A single matching
normal member or moderator release vetoes the pattern.

- **Fragments.** The gate distinguishes a prefix, middle, suffix and standalone name. Evidence can span
  positions only when at least two accounts support the incoming position and two support another one.
- **Structure.** At least 10 controls must have complete profiles. At least one must share the joiner's
  profile traits, script and word count but differ in word-length buckets or capitalization.
  Known photo counts include zero and multiple photos.
  A control with an unknown profile still counts toward the 20 and vetoes a matching name structure.

A qualifying match can trigger a permanent ban immediately. The gate skips raids, exempt members and
existing join-rule holdouts without drawing another sample. It rechecks the account, name and permissions
before acting. It records `profile_name_pattern` and tells moderators how to reverse the ban with `/unban`.
If a service message starts verification and the bot restarts before receiving the corresponding membership
update, it keeps the existing prompt. Existing members are never banned in bulk.
The separate [name review checks](#join-rules) still require a moderator's decision.

### Profile weights and pairs

The bot recalculates weights from attributable human removals, explicit releases and eligible
regular members, including mature passers and active trusted members. Each account contributes one
eligible observation from its latest membership episode, using only traits observed by the time
of the decision. Unknown traits stay unknown. Automatic
rule bans supply no positive votes. Reversals and unbans withdraw support. The bot excludes the
subject's vote without cancelling a release veto.

Each signal needs known values for at least five removed accounts and five controls (released
and regular combined). Each side's rate is `(hits + 0.5) / (known + 1)`. The bot rounds
`100 × log10(removed rate / control rate)` and limits it to −100 through +100. Single signals
whose direction one changed observation could reverse get zero weight.

The learner assigns separate weights to a name containing emoji and a match to a known status rule.
Both weights only break ties in member sweeps. Neither signal can enter a feedback review pair,
even alongside another strong signal. [Exact emoji join rules](#exact-emoji-rules) still require
the specific name sequence or status design in the same group. Their thresholds, control vetoes
and withdrawal checks still apply.

A review pair needs independent sources and at least one of these signals — a promotional name,
a shared avatar, a bio ad term or a destination in the bio or personal channel. At least five
removed accounts must match across two or more UTC dates, the smoothed rate ratio must reach 3
and no control may match.

- **Direct joins.** With `LEARNER_PROFILE_SIGNALS=on` and `JOIN_RULES=auto`, a pair can open a
  review for an eligible gated supergroup join after earlier checks. The gate reuses the current
  identity and any profile already fetched. This check skips holdouts and exempt members. It
  does not fetch photos, so pairs requiring a missing or shared avatar cannot trigger it.
  Before a moderator bans someone, the bot rechecks the member, bound identity and qualifying pair. Withdrawn support
  prevents that ban while leaving release available. An unanswered card returns to normal verification.
- **Sweeps.** With profile signals enabled, each scan uses one snapshot. The strongest positive and
  strongest negative weights are added. Ties within a batch sort by this value, then avatar style
  weight and finally user ID. Eligibility, scores and reasons stay unchanged. A pause takes effect
  before sorting the next page.

### Message similarity and Gemini

An original text offer from a New or Recent sender can open a standard moderation card when no
other action or review takes precedence. Commands, replies, forwards, media, rich messages, warnings
and exempt destinations are excluded. A pending feedback review adds no points and does not count as
a prior offense. It cannot turn a later departure into an automatic ban. [Card actions](moderation.md#learning)
require fresh evidence checks.

The bot compares distinct character trigrams in normalized text using Sørensen–Dice similarity.
It uses up to 1,000 characters, requires at least ten distinct trigrams and skips incoming text
shorter than 12 characters. Reference examples need at least 12 alphabetic characters.
Each rule needs qualifying examples from three other senders on at least two UTC dates.
Each example must match the same reference at 86% or higher. A 70% match to a local negative or
fixed hard negative vetoes the reference or incoming text.

Alongside confirmed cases, the bot can reuse text accepted by [automatic teaching](moderation.md#automatic-teaching-after-a-removal)
after a human `/kick`. It checks the source group's account HMAC, the still-valid human removal
and the original text saved at the time. The teaching timestamp must be within 60 seconds before
or at the removal. This links the text to the removal without identifying which post the moderator
replied to. No missing text is reconstructed. Captions, bios, duplicate blacklist copies and
automatic labels alone supply no votes through this route.

| Similarity | When the bot can request review |
|---|---|
| At least 86% | Text evidence alone suffices. |
| 70% to below 86% | `LLM_MODE=assist` and a qualifying Gemini Decision 2 text score already recorded for this revision are also required. |
| Below 70% | No feedback review. |

For cases, the bot reuses only an unambiguous `gemini-decision-2` verdict tied to the same text
revision. For qualifying `/kick` examples it uses the saved Gemini text score.
The three supporting bands are 0.70–0.79, 0.80–0.89 and 0.90–1.00. The same band
needs positive examples from three other senders across at least two UTC dates and no negative
example. Each sender counts once, with negatives taking precedence. Only an explicit human
legitimacy decision or **不是廣告** linked to the scored revision counts as a negative for the band.
An undo or unban withdraws support and can veto a similar text match without creating a negative
Gemini example. A score alone cannot trigger review. The bot rechecks the supporting examples
before using a cached match.

Approved members, Veterans, members with three clean messages or 30 days of membership and those
with an active join-rule exemption skip additional feedback reviews. The bot also checks retained
moderator clearances, negative examples, unbans and reversals before sending a review.
An automatic verification pass alone does not exempt later messages.
The gate keeps its separate prior-pass exemption.

## Current-member controls

At startup and hourly, the worker looks for existing members with missing profile data in Confirmed or
Enforce groups with `LEARNER_MODE=on`, `JOIN_RULES=auto` and a separate admin chat. It skips profile
attribution test chats. A first-post lookup or an old verification record alone cannot establish that
all traits are known. Members need a history free of risk flags and adverse events. In the last
30 days of the current membership episode, they must have at least one credited clean message,
ordinary posting activity spanning at least 48 hours with no edits, or an eligible verification pass at least
24 hours old. Replies are allowed. A silent passer can be sampled but cannot count toward the baseline.

**Which posts count toward the emoji baseline?** Older timestamps spanning 48 hours with no adverse
signals can justify a lookup. A matching profile can veto a rule, but the timestamps alone add nobody
to the baseline. To count through this route, the bot must have checked two low-scoring original
messages from the member at least 48 hours apart during the same membership episode in the last
30 days. The member's first-ever post may be older. Both qualifying messages must score below 2
and be free of links and other destinations, with no disqualifying activity in the window.
The bot stores only [daily activity times](privacy.md) for this check.

An eligible first post after verification and an independently credited clean message remain separate
ways to qualify. For clean-message credit, the bot also checks the Telegram post time against the
same membership episode and 30-day window. After a rejoin, a delayed post from an earlier stay
cannot qualify. Editing a message, even just its formatting, does not count as a new post.

Each round offers one slot per group before any extra slots. A group can get up to two extra slots
per round if at least three distinct accounts removed by human moderators in the last 30 days shared
the same name emoji sequence or the same exact status rule at entry. The two kinds count separately.
This affects scheduling only. The worker rotates the first cohort daily among verified posters and active
trusted members, other eligible passers, and other clean contributors. Within a group, first checks
precede retries. The first allocation reserves up to half the available slots (rounded up) for
follow-ups. Trusted sampling and follow-ups can each fill unused slots. Queued requests count toward
the UTC-day budget, and recorded attempts survive restarts. The worker queues each group and account
pair once, preferring the combined lookup. It saves a name-review record only if the separate
name-review requirements also hold.

The waiting periods run from the observation or attempt, independent of UTC midnight. Complete
observations cover 30 days, partial observations delay another check for seven days, and recorded
attempts without a saved observation delay it for three days. When the local classifier is unavailable,
a known photo digest suffices for photo coverage. Missing style alone triggers no seven-day retry and
contributes no style vote. The bot checks the current
Telegram role and identity, excluding bots, admins and departed members. It rechecks eligibility
before saving within 180 seconds of the claim and on the same UTC day.

- **Exact emoji rules** compare each observation separately. Missing fields stay unknown. A trusted
  member needs recent clean activity. A pass must predate or coincide with the observation. The baseline
  retains eligible first posts after verification in the configured lookback window. It also includes
  members with qualifying 30-day activity as described above, including trusted members. If a pass is
  recorded, activity must follow the latest pass and the member needs an eligible mature pass.
  Recent activity can qualify a separate join, trusted sample or follow-up observation from the same
  membership episode within 30 days. Traits from different observations never combine. An account can
  count once per category in its group, so the baseline can overlap with trusted members and passers.
  Posting activity alone never establishes a verification pass. A full match in any eligible control
  category vetoes the rule. A later miss cannot cancel an earlier eligible veto.
- **Avatar style** uses the latest eligible observation for a regular-member vote only. Posting
  48 hours apart alone earns no style vote. A missing or
  uncertain newer photo supersedes the earlier regular vote. It cannot replace a human removal or release.

These checks never rewrite a join, increase join-time coverage, supply removal evidence or lower the
activation thresholds. Ordinary join rules still use the original observations.

## Join rules

The **❎ 管理員移出** button on the group's verification prompt supplies evidence after the bot checks the
moderator and current member and Telegram confirms the ban. A failed request or timeout does not count as a
moderator decision. Rule ban notices identify the rule, the matching traits and the source of the evidence
behind the proposal. Use `/learned` to inspect the rule.

With `LEARNER_MODE=on`, `JOIN_RULES=auto`, a separate admin chat and Confirmed or Enforce mode, a direct join
can also open a **name review** without a bio link. The card shows its reason. The following checks only
request human review. If nobody responds, ordinary verification resumes.

- A narrowly defined combination of promotion terms in the name can surface immediately, even when a seller
  changes the surrounding letters or serial number.
- The bot compares the normalized name against the latest 256 qualifying removals from the same group in the
  preceding 30 days. Two different other accounts with that name suffice. One suffices when its recorded avatar
  also matches the new join's Telegram file identifier. Existing bans must match the recorded decision and
  still be in effect. Missing historical photos cannot be reconstructed.
- Different names and photos can qualify through a repeated pattern. At least five distinct moderator removals
  across two UTC dates in the last 30 days must match the same group, name format, username presence, single
  profile photo and bio flags. At least 20 distinct known controls must be available, including five trusted
  accounts. A matching trusted account or qualifying pass, including a moderator release, vetoes this signal.
  The comparison uses the number of photos. It does not inspect faces or image contents.

Name-pattern review counts distinct accounts in the source group. In addition to join snapshots, it can use
a complete later observation of an active approved member, Veteran or member with at least three credited
messages. A member who passed verification at least 24 hours ago without risk and earned clean-message
credit after that pass can also count as an ordinary control. Later observations require clean activity in
the past 30 days, the same membership and no adverse evidence. Each observation is evaluated separately.
A later miss cannot cancel an earlier veto. A matching pass can still veto a pattern even if it is too recent
or flagged and therefore cannot contribute to the count. Name-review records alone cannot activate ban rules.

For a possible peer or pattern match, the gate can wait up to 1.5 seconds for the existing profile worker.
Lookup limits still apply. A missing photo is never a match. The bot checks the evidence again before it acts
on a ban button. New name classifications start with newly observed joins. Earlier rows remain unknown.

Join rules combine two or three traits from the time of the join. Modifiers include Premium, a Latin-only
name, a styled name, a multiword English name, a long uppercase English word, no username, no avatar, a bio,
a personal channel, and a Telegram user ID at or above the configured new-account cutoff. The two new English
formats require a shared avatar, a confirmed bio destination or bio ad words. A rule can count only one name
trait. Anchors include a high-risk promotional name, a bio destination, a confirmed bio destination, bio ad
words, a personal-channel destination, and an avatar shared with at least two other moderator-removed accounts
in the same group. Each peer's removal must predate the direct join, and its matching avatar must already have been
observed by the time of that join. The bot stores the shared-avatar result when the qualifying join-time lookup
completes. Mining and enforcement use that saved result even after peer records expire or are reversed. An episode
without a saved result has unknown shared-avatar evidence. Each rule retains its creation-time cutoff. Profile
traits on join episodes count only when a full join-time lookup completes within 180 seconds of the direct gate,
including at exactly 180 seconds. Unknown traits exclude the observation from both the hit count and the denominator
for that rule.

A rule needs at least two independent traits if it has an anchor, or three modifiers otherwise. An implied trait
such as having a bio adds no independent support to a confirmed bio destination. The miner skips proposals with
implied traits or contradictory pairs such as no avatar and a shared avatar.

The scheduled miner and `/digest` share an hourly check. The miner compares the current inputs' fingerprint with
the last recorded one and runs only when it changes. It counts moderator removals, repeated verification rejections,
unstarted timeouts, and raid joiners separately. It excludes accounts with a join-rule ban from every evidence group.
Each pooled candidate needs five distinct matching accounts over at least two days from one group, Laplace-smoothed lift of
at least 3, at least 20 known baseline episodes with a hit rate below 2%, and five distinct trusted accounts with
known traits. A modifier-only candidate needs three traits, lift of at least 5, and ten distinct matching accounts
over three days in one group.

For ordinary rules, the miner pools 30 days of controls from groups where the learner is enabled and moderation is not Off. It excludes
an account from controls in every group if, in the last 30 days, the account supplied moderator-removal, repeated
verification-rejection, unstarted-timeout, or raid-join evidence in any group, or was removed by a human moderator.
Each account counts once. Sampled and Veteran profiles can supply known traits for the five trusted accounts. The
miner checks a later trusted profile and the frozen join profile as separate observations. Newly captured profiles
preserve the values from each lookup, and fields missing from a partial lookup stay unknown. A hit in any known
trusted observation or on any eligible pass at least 24 hours old vetoes the candidate, even if a newer observation missed
or the pass has risk flags. Posting does not disqualify a passer. The baseline uses episodes of members who posted
cleanly, excluding positive and trusted episodes.

The miner prefers smaller matching trait sets, avoids subsets and supersets of all stored rules, including suspended
and disabled rules, and avoids overlap with rules already selected in the run. It creates up to three shadow rules
per run and announces each new rule in the configured admin chat. Admins, members added by admins, and approved
members are exempt from join-rule matching.
Returning members follow the normal gate with no join-rule hit if they were Veterans, have at least three clean
messages, or previously passed direct verification in the same group. The exemption keeps previously observed
Veteran status across repeated rejoins and retains the direct-pass marker when old sessions are pruned.

At the hourly check, automatic activation requires 72 hours in shadow, enough distinct accounts first
matched during that period, five distinct matching accounts removed by moderators in the last 30 days,
and enough eligible passers. Pooled rules require ten shadow hits and 30 mature passers.
[Exact emoji rules](#activity-based-thresholds) use group-specific thresholds. Each qualifying passer
must have passed at least 24 hours ago with no session risk flags and known values for
every trait in the rule. Ordinary rules use a qualifying join-time lookup for those passes. Exact emoji rules
can also use [current-member controls](#current-member-controls). The evidence window is
fixed at 30 days. Repeated verification rejections, unstarted timeouts, and raid joins can support proposals. Only
moderator removals count toward the five-account activation requirement. Join-rule bans are excluded from positive
evidence. All eligible controls must have zero matches. Trusted members, recent passers and passers with risk flags
can veto activation. Trust alone, recent passes and flagged passes never count toward the passer minimum.
The same veto applies when an admin approves a new
rule early.

`/learned` lists join rules after feature rules and shows state and distinct shadow-hit accounts. `/digest` reports
mining counts and the conditions holding each displayed shadow rule back. An administrator of the configured admin chat
can disable a rule from either command. Early approval requires zero current control matches and is unavailable
for exact emoji rules. With
`JOIN_RULES=shadow`, all hits are observational and activation is refused. Local join-rule mining and activation
run independently of the phrase learner's pause switch, proposal interval, LLM credentials and LLM call budget.

In Enforce or Confirmed mode, with a separate admin chat configured and the learner running, an active rule can permanently
ban a matching joiner before any verification prompt. Active rules record shadow hits when enforcement is unavailable.
The deterministic 10% holdout uses HMAC-SHA-256 over a versioned holdout label and the group and account IDs,
keyed with the configured admin chat's existing learner HMAC secret. Every rule uses the same assignment for
that group and account across restarts. A held-out member goes through the ordinary gate, and every matching
active rule records the verification session on its holdout hit. When a ban applies, every other eligible rule
that matched records a shadow hit for recovery.
Shadow and Off source groups only record would-be hits. Profile-dependent enforcement uses the join lookup budget
and respects the Telegram rate-limit pause. An unavailable profile falls back to the ordinary gate. A late result
can record a shadow hit. Profile capture requires the learner and a mode other than Off in the source chat.
When Telegram's ban response is ambiguous, the bot leaves the verification mute in place and sends an admin
review card. The bot makes no further automatic ban attempt for that join. A moderator's Ban action is recorded
as a human ban, without rule hits or counters. Release can suspend the selected rule and the other rules that
matched during their current observation periods. See [Moderation](moderation.md#learned-join-rules) for card
delivery and how moderators resolve pending bans.

A holdout that passes verification without a human approval immediately returns the rules that recorded that session's holdout
to shadow across groups and sends a notice to the admin chat for each rule. A review opens for each matching rule
and pass. The verification sweep checks these reviews without waiting for new joins. Each review needs a recorded
human moderator removal of the same account in the same group, after the pass and before its 24-hour deadline.
A kick made by banning and unbanning within five seconds by the same moderator can confirm the review.
A rule resumes when every open review is confirmed, activation support still holds, and no control matches. The
rule keeps its earlier shadow evidence. Ordinary rules can skip the 72-hour wait for this check. Exact emoji
rules require a matching human removal for each holdout. The bot compares the shadow duration and hit count
saved at original activation with the current thresholds. Neither time nor hits accumulated while active
or under review can fill a gap. Missing or insufficient evidence prevents resumption. Any unconfirmed review
that reaches its deadline suspends the rule. The rule is also suspended at the last deadline if it still cannot
resume. The bot announces the suspension. A later human release, disable or other suspension clears the reviews.
An administrator can use Re-observe to discard the reviews and start a fresh shadow period.

Each successful rule ban outside a raid checks the number of distinct accounts the rule banned outside raids across
groups in the last 60 minutes. The raid status at the time of a ban determines whether it counts.
The rule is suspended when the count exceeds both 10 and three times its average hourly rate of distinct matches
during its preceding shadow period. The shadow rate uses a minimum period of one hour. A rule approved early
without shadow matches starts with a shadow rate of zero.

Each permanent ban accepted during a raid counts toward `JOIN_RULE_RAID_BAN_CEILING` (50 by default). The ceiling
counts distinct accounts banned by that rule during raids across all groups in the rolling last 60 minutes.
The ban that reaches the ceiling suspends the rule and alerts the admin chat. Later matches of the suspended rule
follow ordinary raid removal. The bot sends individual ban notices for bans outside raids. The final raid card
and the interim cards for open manual raids with rule bans report per-rule counts and offer bulk unban for that
raid. The first interim card is due after 24 hours and the next ones at 24-hour intervals. The raid buttons can
lift an older ban while it is still attributed to that raid. `/learned` and private appeals keep their usual
24-hour and 30-day windows.

The hourly lifecycle pass returns an active rule to shadow after 14 days without a ban, shadow or holdout hit.
For a rule with no hits since activation, the 14 days start at activation. The bot notifies the admin chat and
starts a fresh shadow period. Admins can also return a suspended rule to shadow from `/learned` to observe it again.
Reactivation requires another 72 hours, fresh shadow hits and the usual activation checks. Early approval remains
available for new proposals except exact emoji rules. The bot also ages existing rules while the learner is off.

A human decision that an account hit by a shadow or active rule is legitimate suspends the rule across all groups.
Admin approval from the gate prompt or a native release by a human moderator, a legitimate or undo decision,
and a successful unban qualify. Human approval of a held-out joiner suspends every matching rule immediately.
A native unban reported by Telegram also suspends the rule that owns the current ban and rules with matching
hits from their current shadow period. If the owner re-observed a rule, hits in the exact second that observation
started are excluded. This can include an unban by an admin bot or an anonymous admin when
the bot identifies the ban as a pending or recorded rule ban. Other native unbans require a human with current
ban rights to suspend matching rules. A same-moderator kick grants no exemption and leaves rules under
observation. An account released from a rule ban gets
a 24-hour exemption from all join rules in that group. A verification pass contributes to the passer controls. See
[Moderation](moderation.md#learned-join-rules) for the ban notice, bulk unban, rejoin exemption and appeal controls.

### Exact emoji rules

The learner can pair an exact emoji sequence in a display name or an exact Telegram status with one
or two other traits. It needs no URL or predefined emoji list. At least one trait must be independent.
A name pattern alone cannot corroborate name emoji, nor can Premium alone corroborate a status.
Name matching preserves emoji order and repetitions. A status must match an existing active rule for
that custom emoji ID. A different design from the same set does not qualify. If the photo lookup fails,
the bot can still match an exact status with identity traits. Other profile traits remain unknown.

With join-rule learning enabled, the first page of `/learned` shows progress for groups in the shared
review pool as space permits. The avatar and emoji summaries cover up to four groups together.
The bot checks the requester's admin rights in each source group
and omits groups it cannot confirm. Everyone who can read the shared review chat can see the reply.
It reports name sequences and statuses separately, before combining
them with other traits. Meeting these counts alone cannot activate a rule.

- **Removals** gives the account and UTC date counts for the single pattern shared by the most
  distinct accounts removed by human moderators in that group. Ties favor more dates.
- **Baseline, trusted and passed** count distinct accounts with known observations, including known
  absence. Removals and eligible first posts after verification use `LEARNER_LOOKBACK_DAYS`
  (14 by default). The baseline also includes accounts meeting the [30-day posting conditions](#current-member-controls).
  Trusted accounts and eligible passers who passed at least 24 hours ago use the last 30 days.

**近 30 天補查** reports lookup coverage separately. It counts the latest saved follow-up per account
in each group over the last 30 days, provided it still belongs to the current membership episode.
**確無狀態** means the status was absent or expired. **狀態未知** includes unreadable statuses and
those without an exact active rule. **頭貼分類** counts results from the pinned model and can overlap
either status count. Coverage may appear even when no controls qualify. Only eligible controls with
the required traits count toward a rule's thresholds.

Unlike pooled rules, these rules count distinct accounts in the source group only. A human moderator's
explicit rejection with confirmed removal or a verified kick can count. Withdrawn decisions, automatic
bans, failed challenges, timeouts and raid joins cannot supply support. A removal in another group does
not erase a local counterexample. [Backfill](moderation.md#host-maintenance-and-manual-nominations)
can recover missing observations without creating removal evidence.

- A proposal needs five matching removals across at least two UTC dates, smoothed lift of at least 3,
  the group's baseline target and five known trusted accounts. A full match by even one eligible
  baseline account, trusted member or passer vetoes the proposal.
- Activation requires 72 real hours in shadow and enough distinct accounts first matched on new
  joins in that group during the observation period. Historical training accounts cannot be
  backfilled as shadow hits. Admins cannot activate an exact emoji rule early.
- Only eligible gated direct joins in the source group can trigger enforcement. The usual exemptions,
  10% holdout and [pre-ban checks](moderation.md#learned-join-rules) apply.

#### Activity-based thresholds

Only exact name emoji and exact status rules use group activity. Pooled rules keep the minimums
of 20 baseline accounts, 30 eligible mature passers and ten shadow hits. Every hour the learner counts distinct
accounts in each group over the preceding 30 days.

| Population | Who counts |
|---|---|
| A | Current non-admin members observed posting during this membership episode |
| R | Accounts that passed direct verification at least 24 hours ago, before filtering by role, session risk or known traits |

For each population independently, use the larger of its current count and its highest hourly count
in the past 72 hours. Round each division up, then apply the limits.

| Target | Calculation | Range |
|---|---|---|
| Baseline | `ceil(A / 4)` | 10–20 |
| Mature passers | `min(ceil(A / 6), ceil(2 × R / 3))` | 8–30 |

The **shadow hit minimum** is `ceil(M / 3)`, limited to 3–10 distinct accounts. M is the mature
passer minimum currently in force. For example, if the effective minimum is ten mature passers,
the rule needs four new shadow hits. If only nine passers qualify for the full combination,
activation is blocked. Extra baseline or trusted accounts cannot make up the difference.

The miner can start a qualifying candidate's 72-hour shadow period while the group accumulates hourly
samples. New join hits count from the start of that period. When the group reaches 72 continuous
hours of measurements, all exact emoji rules are checked against the measured thresholds. A rule
that has already completed its own 72 hours needs no second waiting period.

During the database's first 72 hours of uninterrupted measurements, an established group can use
retained history immediately to set proposal targets and estimate how many shadow hits it will need.
It must have a nonempty sample at the database's first
measurement. Groups added later cannot use this option. Both a post and a direct verification pass
must be recorded at least 72 hours before that first measurement.

The estimate counts distinct accounts from 30 days before the first measurement through the present,
counting passes only once they are 24 hours old. Speaker evidence includes the first and last posts
in each membership episode and original post times in the daily activity records, including credited
posts. An adverse event timestamp alone cannot establish a post. The estimate includes records after a departure,
ban or change of role. For each population the bot takes the highest historical estimate, measured
peak or current count. This creates no hourly samples, qualifying controls or rule hits.

Until 72 continuous hours are measured, activation and enforcement still require 20 baseline
accounts, 30 mature passers and ten distinct shadow hits. This includes existing shadow rules,
active rules and pending automatic bans, even when historical estimates are available.
A later gap restores those minimums.
Retained history cannot bridge it. An hour with both populations at zero breaks continuity. For the
first two minutes of an hour, the previous hour's sample is still fresh while the worker records the
new one.

`/learned` shows current populations and the required number of distinct shadow hits. When retained
history is used, it shows the actual hours measured separately. Progress denominators show targets.
When the targets differ from the effective requirements, it distinguishes the projected hit count
from the number currently required.
`/digest` shows the last recorded check for listed shadow emoji rules, when available. Compare
`hits` with `required_shadow_hits` and `mature_passers` with `required_mature`. Also check
`required_baseline`, `matching_controls` and `blocked`.

The bot saves the rule's shadow duration and distinct hit count at activation. Hourly checks and
the final check before a ban compare that record with the current requirement. Later matches cannot
make up a shortfall. If the requirement rises beyond the saved count, the bot skips the ban and
returns the rule to shadow at the hourly check. It also rechecks the control thresholds, excluding
the joiner from the evidence for that ban. Human releases, unbans, evidence withdrawals and holdouts
keep their existing effects.

## Avatar style

The optional [local classifier](configuration.md#local-avatar-style) labels thumbnails as anime or
non-anime. It picks the JPEG closest to 320 × 320 pixels among eligible thumbnails (96–640 pixels
per side, up to 256 KiB). It skips unusable images and predictions below 90% confidence. The label describes the image
style only. Shared-avatar checks still compare Telegram identifiers.

The bot counts each account once per group over the last 30 days. It rechecks evidence for human removals,
explicit moderator releases and regular members (eligible verification passers or members with recent clean activity).
Reversed evidence drops out. [Historical backfill](moderation.md#host-maintenance-and-manual-nominations)
requires a matching photo identifier. The first page of `/learned` shows separate counts and weights as
space permits, only for groups where the requesting review admin also has administrator rights.

For each candidate the bot excludes that account, then compares the style's share among removals with
its share among releases and regular members combined. Either style can raise or lower priority
(−100 to +100). Fewer than five accounts on either side, an inconclusive difference or conflicting
control evidence gives zero weight. Missing classifications have no effect.

The weight breaks ties within a sweep batch after candidates qualify. A profile review may also show a
cached hint. Style never changes the score, opens a review or triggers a ban. Existing sweep cards keep
their original hints and row numbers when the evidence changes.

## Member sweep

In the configured private admin chat, a source-group moderator can run `/sweep` to see available groups
or `/sweep <part of group name>` to narrow the list. Both show up to 12 buttons and wait for a selection,
even for a single match. Only the requester can choose a group on the original message within five minutes.
The bot checks up to 32 sources within eight seconds. If a group is missing, use its full ID or a message
link. A Telegram Web K link such as `https://web.telegram.org/k/#-42` also opens a picker because the
number can refer to a basic group or a supergroup.

To start immediately, use `/sweep <group> [cursor]` with any of these identifiers:

- The full negative group ID. For a supergroup, you can omit the minus sign or supply the bare channel
  ID. The bot adds 1,000,000,000,000 to the bare ID and negates the result.
- A public group's `@username`, `t.me/username` or `t.me/username/message_id`.
- A private group's message link, `t.me/c/channel_id/message_id`. Invite links are unsupported.

Omit the cursor to scan all members the bot has observed,
or supply a cursor from an older sweep to start after that user ID. The bot scans automatically in
ascending user ID order, up to the highest ID on the list when the sweep began. A restart interrupts
the scan and it does not resume automatically.

The bot reads up to 12 entries per batch and checks up to three members concurrently. It posts one
review card for each batch with candidates. A sweep never removes or bans anyone automatically.
Each card explains the scores. A clearly promotional, high-risk display name can qualify a member
for manual review on its own, as can a confirmed profile destination or a qualifying shared avatar.
Latin lettering, decorative text and repeated verification rejections only add to the score.

The final report counts entries read, successfully bound cards, candidates on those cards and members
with incomplete live lookups. Some candidates may also have incomplete lookups. In a private review
supergroup, Telegram buttons open each original card. Other chats show card numbers.

If there are candidates, the bot also tries to send one **`sweep.html`** file after the card index.
Open it offline in a browser to search names, user IDs, reasons or card numbers and sort by score
or original card order. This read-only snapshot includes each candidate's score and links to the
original cards where Telegram supports them. Return to Telegram for current status and decisions.
The cards and index remain available if the file exceeds 10 MiB or delivery fails.
**Do not forward the file. It contains member information.**

On ordinary sweeps and [A/B nomination cards](moderation.md#host-maintenance-and-manual-nominations),
tap a name to open the profile. Telegram link offsets and lengths use UTF-16, so emoji in a name stay
within the link. New long-lived cards use `tg://user?id=` links with the recorded numeric user ID, so
a reassigned username cannot redirect the link to another account.
Use the buttons to select members. Selection alone changes no permissions. Actions target the recorded
numeric ID. Check it before acting, since usernames can change.

New cards start with an empty selection. Once the bot binds the batch to the original Telegram message,
it stays open until decided, including across restarts. An unbound batch expires after 15 minutes. Older
cards keep their original expiry. An expired card cannot be reopened.

The initiating moderator can select individuals or all pending entries on the page, then choose **Kick**
for a 60-second removal or **Ban** for a permanent ban. Each action must start within 15 minutes of that
decision. Unselected members keep their original row numbers on the same card. An attempted entry cannot
be submitted again, even if the result is uncertain. The card closes when all entries have been handled
or the moderator chooses **Skip** for the rest. Telegram can also remove the member's messages on a ban.
The bot rechecks permissions, membership and protections before acting, even if the card has been open
for a long time. A later rejoin invalidates the old entry.

The review group owner can also [reply with `/kick`](moderation.md#permanent-bans-from-the-review-group)
on a sweep they initiated. This permanently bans the named rows and leaves other pending rows available.
Use `/sweepstatus <number>` to inspect saved results. If a result is uncertain, check the source group's
ban list before taking further action.
