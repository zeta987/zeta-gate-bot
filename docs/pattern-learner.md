# Pattern learner

English · [正體中文](zh-TW/pattern-learner.md) · [README](../README.md)

The learner collects examples from admin decisions. Confirming an ad or using `/kick` in reply to an ad supplies a positive example. A reply `/kick` positive is used only while the sender remains banned in the source group. If a message has ever been marked normal, undone or marked not an ad, every positive example for that message is excluded. The learner also backfills examples from eligible existing cases with retained flagged text.

The learner asks OpenAI's `gpt-6-luna` for up to five literal rules. A rule is either a single word or a template of two or three ordered tokens. Each proposal must match confirmed ads from enough distinct senders, and it must pass both the local negative examples and the fixed corpus. A scheduled run skips the API call when there are no new positive examples since the last successful run.

- `/digest` runs the learner once and replies with diagnostics. In the digest, tick the proposals you want or select all. Use **查看樣本** to page through matching excerpts one at a time in the same message, then apply or reject the selected proposals.
- `/learned` lists five global rules per page. Each entry shows its state, shadow and active hit counts, review card count, confirmed-ad count and not-an-ad count. Administrators can disable individual rules, or pause and resume shadow matching and review submission.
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
| `LEARNER_CARDS_PER_HOUR` | `10` | Hourly review card limit per source chat. Counts survive restarts. `0` or less stops new cards. |
| `LEARNER_PROFILE_LOOKUPS_PER_HOUR` | `180` | Shared hourly limit for join-time and other background member profile lookups. `0` disables lookups. |
| `LEARNER_TRUSTED_SAMPLE_PER_DAY` | `30` | Trusted member profiles sampled across moderated chats per UTC day. `0` disables sampling. |
| `LEARNER_NEW_ACCOUNT_ID_CUTOFF` | `8000000000` | Positive integer cutoff used to derive the new-account feature at mining time. Telegram user IDs at or above the cutoff match. |
| `JOIN_RULES` | `auto` | `auto` and `shadow` record identity-only shadow hits for gated direct joins. With `LEARNER_MODE=on`, they also enable local mining and allow profile-based shadow hits in groups with moderation enabled. `off` stops join-rule mining and hit recording. |
| `LEARNER_PROFILE_SIGNALS` | `on` | `on` records strong profile signals for the `/learned` counters. `off` stops recording new signals. |
| `LEARNER_TIMEOUT_MS` | `120000` | Deadline per learner call in milliseconds, clamped to 1–300000. |

**Privacy.**
- Pending review excerpts and revision snapshots are stored in the database, and the excerpts are shown in the admin chat. On expiry, both the text and the snapshots are cleared from the review records.
- The normalised text of messages marked not an ad is kept for 30 days for local checks.
- Once a case is confirmed, its revision data follows the standard case retention period.
- OpenAI receives the normalised text of valid positive examples and fixed corpus samples.
- The learner and the decision AI have separate budgets and settings.

The kicked-account section in the learner digest uses episode timestamps and outcomes, plus only flags,
coarse buckets and chat-keyed HMACs for profile and message features. Episode data expires after 30 days,
measured from the latest leave, outcome or reversal, or from the last activity for active episodes.
Background `getChat` and `getUserProfilePhotos` (limit 1) lookups collect learner evidence in chats with moderation
and the learner enabled. Admins and channel senders are excluded. Five events can trigger a lookup.

- **Direct gated join.** The learner queues an asynchronous lookup for the joiner's avatar, bio and personal channel. In raid mode it samples joiners whose Telegram user ID is divisible by five, up to 12 per chat in any 60-second period, including across restarts. The gate proceeds independently of the lookup.
- **Recent observed join.** A first post or a profile pointer within seven days of an observed join can trigger a lookup for an unapproved member with fewer than three clean messages.
- **Silent member's first post.** The first observed post in an episode can trigger a lookup for an unapproved member with zero clean messages, regardless of join time. The member must have had no profile lookup in that chat in the previous 30 days.
- **Outcome.** An unreversed positive outcome can trigger a one-time lookup for its episode, including episodes without an observed join. It uses the existing 24-hour member cooldown.
- **Trusted daily sample.** Once per UTC day the learner samples approved members, Veterans, or members with at least three clean messages. They must have posted in the last 14 days and had no profile lookup in the last 30 days. The lookup records the same identity flags used for other members. The sample counts only in the trusted group.

All five share the hourly limit, per-call timeout, 429 pause, and bounded queue. Join-time lookups have the highest
priority, followed by ordinary jobs and then the trusted sample. When sampling is enabled at an hourly rate of two
or more, its reserve is one sixth of the hourly allowance rounded down and capped by the daily sample limit, with
a minimum of one slot. Sample requests expire at UTC midnight. If a Telegram pause begins during the membership
check or the profile requests, the member remains eligible for a later sample. The learner releases any claim
already recorded for that interrupted sample.

At rates of three or more, first-post, profile-pointer, and outcome lookups have an exclusive floor of one sixth of
the hourly rate, rounded down to a minimum of one slot. Join-time lookups can use only the remainder after this
floor and the trusted reserve in each rolling hour. Ordinary lookups can also use any unused join capacity.
With sampling enabled, rates of 1, 2, 3, and 6 give join lookups 1, 1, 1, and 4 slots respectively. Rates below
three have no exclusive learning floor. When the join share or the shared non-sample allowance is exhausted, the
worker drops waiting join lookups and their profile traits remain unknown. If the queue fills with joins, new
ordinary jobs and samples can replace them. The learner reports a separate cumulative join-drop count in debug logs.

Join-time snapshots and attempts are stored separately from ordinary profile results and cooldowns. An outcome,
first post, profile pointer, trusted sample, or verification-page refresh can still collect updated profile traits.
`/digest` reports ordinary and sample attempts by trigger over the last 24 hours, today's trusted sample attempts,
and 30-day join-time profile coverage. Only a full join-time lookup contributes to the coverage numerator, and
historical direct gates contribute to its denominator. Budget drops affect coverage and leave the queue-full count
for actual queue overflows.
The lookup keeps only flags, buckets, and chat-keyed HMACs for the profile data, with 30-day retention.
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

## Join rules in shadow

Join rules combine two or three traits from the time of the join. The eight modifiers are Premium, a Latin-only
name, a styled name, no username, no avatar, a bio, a personal channel, and a Telegram user ID at or above the
configured new-account cutoff. The five anchors are a bio destination, a confirmed bio destination, bio ad
words, a personal-channel destination, and an avatar shared with at least two other moderator-removed accounts
in the same group. Each peer's removal must predate the direct join, and its matching avatar must already have been
observed by the time of that join. Each rule retains its creation-time cutoff. Profile traits count only when a full
join-time lookup completes within 180 seconds of the direct gate, including at exactly 180 seconds. Unknown traits
exclude the episode from both the hit count and the denominator for that rule.

A rule needs at least two independent traits if it has an anchor, or three modifiers otherwise. An implied trait
such as having a bio adds no independent support to a confirmed bio destination. The miner skips proposals with
implied traits or contradictory pairs such as no avatar and a shared avatar.

The scheduled miner and `/digest` share an hourly check. The miner compares the current inputs' fingerprint with
the last recorded one and runs only when it changes. It counts moderator removals, repeated verification rejections,
unstarted timeouts, and raid joiners separately. It excludes accounts with a join-rule ban from every evidence group.
Each candidate needs five distinct matching accounts over at least two days from one group, Laplace-smoothed lift of
at least 3, at least 20 known baseline episodes with a hit rate below 2%, and five distinct trusted accounts with
known traits. A modifier-only candidate needs three traits, lift of at least 5, and ten distinct matching accounts
over three days in one group.

The miner pools 30 days of controls across groups and counts each control account once. A hit in any known trusted
or mature, risk-free passer episode vetoes the candidate, even if a newer episode missed. Posting does not disqualify
a passer. The baseline uses episodes of members who posted cleanly, excluding positive and trusted episodes.

The miner prefers smaller matching trait sets, avoids subsets and supersets of shadow or active rules and of rules
already selected in the run, and creates up to three shadow rules per run. It announces each new rule in the
configured admin chat. Direct joins, including raid joiners, record shadow hits after gate start for identity-only
rules. A profile-based hit also needs a qualifying join-time lookup. With `LEARNER_MODE=off` or moderation off
for the group, only identity-only rules can record shadow hits. The join creates no learner episode and queues no
profile lookup in either case. Admins, members added by admins, and approved members are exempt. Hits never
trigger bans, restrictions, deletions or review cards.

`/learned` lists join rules after feature rules and shows state and distinct shadow-hit accounts. `/digest` reports
the number of shadow rules and the latest candidate and gate-rejection counts while join-rule mining is enabled.
Local join-rule mining runs independently of the phrase learner's pause switch, proposal interval, LLM credentials,
and LLM call budget.

## Member sweep

From the configured private admin chat, a source-group moderator can run `/sweep <group-id>`. Each page checks up to 12 members already observed by the bot. The card lists the evidence behind each score. Name and verification signals only supplement confirmed profile destinations or qualifying avatar matches. The next-page command includes its cursor.

Cards start with an empty selection and expire after 15 minutes. The initiating moderator can select individuals or the entire page, then choose Kick for a 60-second removal from a verified supergroup or Ban for an indefinite ban. Telegram can also remove the user's messages when it bans them from a supergroup. The bot checks authority, membership and protection again before each action. Use `/sweepstatus <number>` to inspect saved per-user results, including any uncertain response after a restart.
