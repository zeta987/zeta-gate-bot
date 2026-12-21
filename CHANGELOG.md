# Changelog

**English** · [正體中文](CHANGELOG.zh-TW.md)

## v0.1.1 (2026-12-21)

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
