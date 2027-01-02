# Changelog

**English** · [正體中文](CHANGELOG.zh-TW.md)

## v0.1.2 (2027-01-03)

### Added

- **Display name patterns.** The bot can now learn from names that moderators rejected in the same group over the past 30 days and permanently ban a new direct joiner whose name matches.
  - A rejection counts when the account had joined directly, was still awaiting verification, and an admin rejected it through the bot's prompt with the removal confirmed. Declined Telegram join requests do not count, and neither do automatic bans.
  - A fragment pattern covers recurring text in the same position. It needs at least 5 distinct accounts, 3 different full names and 2 UTC dates.
  - A structure pattern covers different names with the same writing system, word count, word length ranges and capitalisation. Username presence, photo count range and bio flags must match too. It needs at least 10 accounts, 5 names and 3 UTC dates.
  - Both need at least 20 eligible comparison accounts, including 5 trusted ones. One matching comparison account or moderator clearance vetoes the pattern.
  - Meeting these counts is not enough to block an account. See the [name pattern requirements](docs/pattern-learner.md#learned-name-patterns) for the remaining conditions.
- **Group feedback.** Admins of both the group and the review chat can run `/learned feedback [page]` in the review chat. The report shows how many rejections qualify, how many accounts the bot compared them with and how many people name patterns blocked. It also lists profile weights, review rules and Gemini sample counts.
- **Review prompts for similar cases.** A combination of two separate traits in one person's profile, or a message similar to a known ad, may send a case to moderators. Neither can trigger automatic action directly. In `assist` mode, a matching message can reuse an existing Gemini score without another model call.
- **Exact emoji rules.** The learner treats an ordered emoji sequence in a name and a Telegram emoji status as separate traits. Each needs another independent trait as supporting evidence. Thresholds adapt to group activity, and a rule activates only after at least 72 hours in shadow with new matches during that period.
- **Optional avatar style hints.** A separately installed local model processes thumbnails in memory. Hints appear only on existing profile review cards and help order tied candidates in a sweep. They never change a score, open a review or trigger any action against an account.
- **Command shortcuts and sweep reports.** Telegram's command menu now includes shortcuts such as `/raid_status` and `/teachall_list`. When a sweep finds candidates, the bot tries to send a searchable, read-only `sweep.html`. Keep the file private and use the original Telegram cards to act.
- **Maintenance previews.** Host operators can preview missing name categories, emoji observations and avatar styles before backfilling them. Restoring observations does not create moderator decisions or bans.

### Changed

- Teaching lists and `/learned` now send every result, split across as many messages as needed. You can still request a single page of a teaching list.
- The learner samples eligible existing members as well as new arrivals. It stores later observations separately from what was known at join time.

### Fixed

- Active speaker counts now include each person once and check that the activity belongs to their current membership.
- Sweeps skip unnecessary Telegram calls on empty pages and recheck permissions before resuming live lookups.

### Upgrading

- **Check automatic bans before upgrading.** Learning is off by default. Name patterns can ban when `LEARNER_MODE=on`, `LEARNER_PROFILE_SIGNALS=on` and `JOIN_RULES=auto` are set, the group has a separate admin chat and the bot runs in `confirmed` or `enforce` mode. They have no 72-hour shadow period, so retained decisions can affect the very next eligible direct join. Name patterns apply to new direct joins and do not ban existing members in bulk.
- **Use shadow mode to hold these bans.** `JOIN_RULES=shadow` stops learned join rules and name patterns from banning anyone. Other protections keep their own settings and may still ban.
- **Reverse a mistaken ban.** Use `/unban` to lift the ban. It does not restore deleted messages.
- **Review the sampling limit.** `LEARNER_TRUSTED_SAMPLE_PER_DAY` now defaults to 120 across all groups, up from 30. Explicit values still apply. The hourly lookup limit still defaults to 180.

## [v0.1.1](https://github.com/zeta987/zeta-gate-bot/releases/tag/v0.1.1) (2026-12-21)

### Added

- **Cross-group moderation.** The current owner of the private review group can issue individual
  unbans and use `/kick` in that group to permanently ban members elsewhere. A ban requires both
  the owner and the bot to have ban rights in the source group. A user ID alone must resolve to
  exactly one eligible group. Otherwise, specify the group or reply to an eligible original card.
  Other review group admins gain no extra rights.
- **Shared examples.** With one sharing pool, the review group owner submits all manual examples
  through `/teachall`. It recognizes URLs, handles, text and attachments and saves each item for
  both blacklist matching and teaching. Local exact matching works without a decision API key.
  An exact match on an ad post can lead to deletion and a permanent ban.
- **Search and private viewing.** `/teachall list [page] [keyword]` searches text fragments, URLs
  and handles locally without calling a model. The list links to saved originals without displaying
  their contents. The bot rechecks the current review group owner and sharing pool before showing
  an original privately, even after the Telegram source message is gone.
- **Bio review.** If a joiner's entire bio matches a link-free example with a clear commercial
  solicitation, that match only triggers review. Moderators can act on the alert card even with AI
  disabled. Status emoji rules still use `/teachstatus`.
- **Raid mode** detects bursts of distinct direct joiners and supports manual activation. During a
  raid, the gate normally removes affected joiners for 60 seconds without a strike. Members who
  already started verification can finish. Gate prompts and the Mini App support Traditional
  Chinese, Simplified Chinese, English, Japanese and Russian.
- **Learned join rules** can stop a matching direct join before verification. Safeguards include a
  verification holdout, review of uncertain bans, appeals and a per-rule limit on raid bans.

### Changed

- **Removal from the verification prompt is permanent.** Two qualifying timeouts without starting
  verification in the same group within seven days also result in a permanent ban. A timeout counts
  only if the prompt arrived within five seconds, verification stayed healthy and no raid overlapped.
- **Finding members.** Reply with `/kick` to an original group post, even one predating the bot.
  For an unknown username, a named moderator with ban rights can select the account privately.
  The bot checks the current username and membership. Only confirmation permanently bans the member.
- **Member sweeps** scan the recorded roster automatically after group selection. Only batches with
  candidates get cards. The summary links to the cards in a private review supergroup. A sweep alone
  takes no action. New bound cards stay open across restarts until resolved. On these cards, **Kick**
  removes for 60 seconds and **Ban** is permanent.

### Fixed

- Teaching replies distinguish disabled Gemini scoring from a request that returned no usable score.
  Both retain local matching features.
- Cross-group lookup skips groups with verified permission denials and stops on unresolved matches.
  Delayed message deletion retries transient failures and respects Telegram rate limits per chat.
  Pending deletion jobs are lost on restart.

### Upgrading

- **Protect the database and backups.** By default, successful manual and automatic teaching stores
  readable text, bios, captions and URLs in SQLite, including hidden links and potentially sensitive
  query parameters. Attachment files are excluded. Older fingerprints are not automatically
  backfilled. See [retention and recovery](docs/privacy.md#teaching-originals).
- **Development builds only.** v0.1.0 did not include `/blacklist` or `/teach`. Both commands and
  the compatibility alias `/black` now display guidance without resubmitting or changing existing items.
  Use `/teachall remove <combined ID>` to withdraw a whole item or resubmit it with `/teachall` to
  fill a missing use or original. **New Gemini assessments send the selected material, including
  attachments, to Google when scoring is enabled.**
- Check `ADMIN_CHAT_ID`, `ALLOWED_CHAT_IDS` and `SHARED_CONFIRMATION_GROUPS` before sharing evidence.
  Sharing defaults to off. Manual examples belong to the exact review group and pool. Use
  `GROUP_LANGUAGE` (default `zh-TW`) and `GROUP_LANGUAGE_OVERRIDES` for public prompts.
- **Existing learner deployments:** `LEARNER_MODE` defaults to `off`, but with it enabled,
  `JOIN_RULES=auto` allows active rules to permanently ban in `confirmed` or `enforce` groups with a
  separate admin chat, even without an OpenAI key. Set `JOIN_RULES=shadow` for observation only.
- **Review data sharing.** Decision AI defaults to `LLM_MODE=off`. With neither provider specified,
  Gemini Decision 2 is primary and OpenAI is the fallback. Check `LLM_PROVIDER`,
  `LLM_FALLBACK_PROVIDER` and the corresponding keys. Recheck any custom `LLM_DELETE_THRESHOLD`
  when switching the primary provider. Even `shadow` can send full text and hidden URLs to Google.
  Review `LLM_BIO_CHAT_IDS` and `LLM_MEDIA_CHAT_IDS`
  before sharing bios or attachments. AI-assisted permanent bans require `LLM_BAN_CHAT_IDS`,
  `assist`, `enforce` and corroborating evidence.
- With one teaching pool and Gemini as primary in `assist`, moderator removals in `confirmed` or
  `enforce` groups can send eligible posts from the preceding 48 hours to Google for automatic
  teaching. See [configuration](docs/configuration.md), [moderation](docs/moderation.md) and
  [privacy](docs/privacy.md).

## [v0.1.0](https://github.com/zeta987/zeta-gate-bot/releases/tag/v0.1.0) (2026-12-07)

Initial release with self-hosted Cap verification, message and edit screening, and moderator review cards.
