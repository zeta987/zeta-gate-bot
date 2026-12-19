# Decision AI

English · [正體中文](zh-TW/decision-ai.md) · [README](../README.md)

The decision AI is **off by default**. It can review newcomer posts, selected profile phrases and attachments. A model verdict alone cannot ban a member. If a call fails, local rules still apply.

By default, Gemini Decision 2 handles the request first. OpenAI Decisions is the fallback. See [configuration](configuration.md#decision-ai) for overrides and single-provider setups.

| Provider | Endpoint | Model | Default cuts (delete / review) |
|---|---|---|---|
| Gemini Decisions | `https://generativelanguage.googleapis.com/v1beta/decisions` | `gemini-decision-2` | 0.7942142 / 0.60 |
| OpenAI Decisions | `https://api.openai.com/v1/decisions` | `gpt-6-luna` | 0.72 / 0.60 |

Both providers ask about commercial offers, contact redirects and intent (6 choices). Only OpenAI also requests `spam_level`. The spam probability is `min(p(commercial_offer), p(contact_redirect), P(ad_or_resale) + P(scam_or_phishing))`.

**Upgrading from Decision 1.** Clear any old threshold overrides to use the new defaults. Cache keys distinguish both the model and its question set. As [Google's migration guide](https://aistudio.google.com/docs/decisions-api#calibration-migration) recommends, validate the cuts on labeled traffic. Use `LLM_MODE=shadow` to compare verdicts with moderator decisions before enabling `assist`.

**Text screening.** The ordinary judge checks New and Recent senders with a score of at least 3 and below 7, provisional campaign evidence or an edit that introduced content. A cloud key offer or multi-service price list with an explicit business referral to a visible, non-exempt handle reaches at least Review. The new review floor alone cannot trigger a repeat-offense mute.

**Ordinary text screening inputs.** The normalised message text (case-folded, Traditional Chinese converted to Simplified, at most 1,000 characters), the previous text of an edited message that was flagged, up to 20 extracted handles and links, the whole hours since the sender joined and their clean-message count. The bot does not add user IDs, names or chat titles as metadata. The prompt tells the model to treat all of this as data and ignore any instructions inside it.

**[Manual examples](moderation.md#manual-examples).** With Gemini as primary and `LLM_MODE` set to `shadow` or
`assist`, `/teach` and `/teachall` can send Google the selected message text or caption, extracted destinations and the actual
attachment for Gemini Decision 2 to assess. This uses no sender history, forwarding metadata or surrounding
conversation. Check the content itself for personal information before submitting it. There is no OpenAI fallback.
Without a verdict, the teaching entry can only prompt review. The blacklist entry created by `/teachall` can
still trigger a ban independently. Later matches use local fingerprints and the stored score.
`/blacklist` and `/teachstatus` skip model assessment.

Once an owner teaching entry has a valid score, submitting the same material again in that pool reuses the
score, including a score of zero. An entry without a score can be assessed again. Simultaneous requests for
identical teaching or supplemental input share one in-flight assessment under the exact cache key. A refused
or failed assessment does not prevent a later retry. Each removal keeps its own authorization and withdrawal checks.

**[Automatic teaching after a removal](moderation.md#automatic-teaching-after-a-removal)** uses a dedicated
Gemini assessment for native moderator removals, `/kick` and successful bans recorded after a human
decision on a join profile review card. The bot assesses each eligible post
separately, including posts that scored low during ordinary moderation. A reply with `/kick` gives the
selected version priority if it is still current and eligible. Original attachments require `LLM_MEDIA_CHAT_IDS`.

In groups with `ACCOUNT_SCAN` enabled and listed in `LLM_BIO_CHAT_IDS`, every nonblank bio the bot
retrieves gets a separate Gemini assessment, even without a local advertising match. The bot first builds
a [de-identified summary](privacy.md#profile-and-media-checks). Post assessments may also use that summary
and [account signals](privacy.md#removal-history), such as commercial wording in a display name or username.

Gemini can see whether the moderator selected the post, whether it changed rapidly and whether a similar
ad previously appeared through a rapid edit. These hints cannot authorize enforcement. The exact cache key
includes the assessment context. Identical requests can share an in-flight assessment or a cached verdict.
The shared daily limit, timeout and circuit breaker still apply, with no fallback provider.
Neither flooding nor a high bio score alone can add an example. Local commercial evidence and all
[exclusions and thresholds](moderation.md#automatic-teaching-after-a-removal) still apply.

Automatic blacklisting requires strong local evidence and a Gemini score of at least
`max(0.98, LLM_DELETE_THRESHOLD)`. Below 0.98, only the full example can be saved for review. It must meet
the configured review threshold and either score at least 0.85 with a clear commercial offer and a real
destination, or score at least 0.60 with [owner corroboration](moderation.md#automatic-teaching-after-a-removal).
These thresholds apply only to teaching after a removal.

For a bio soliciting images at a per-image price, Gemini receives markers for the request, price and
contact type, plus a flag indicating whether it matches a trusted owner example. The literal amount and
owner example stay local. Without an independent sales offer, this route requires a current owner match
and at least `max(0.85, LLM_REVIEW_THRESHOLD)`. Even a verdict of 1.0 can add only the full bio for
review. Its effective score is capped at 0.979. A host-side [profile recheck](moderation.md#host-maintenance-and-manual-nominations)
can obtain a score without creating an example or changing a ban.

**Modes.**

- `shadow`: the AI is called (calls count toward the budget), and its verdict is attached to the case as evidence on the card only.
- `assist` can raise a Review with promotional content to delete and mute for 1 day at the delete cut. A 1-day delete without campaign evidence drops back to Review below the review cut. A refusal or safety block turns "no action" into Review. Warning context prevents tier changes. The originating group must be in `enforce` mode for the AI's delete and mute to execute, whether set through `MODERATION_MODE` or `MODERATION_MODE_OVERRIDES`.

**Optional Gemini checks.** See the [group settings](configuration.md#decision-ai). Empty lists disable all three options. Shadow mode still transmits the selected inputs and consumes the shared call budget. Profile and media checks never use the text fallback.

- **Before PoW.** The shared manual denylist takes priority. For eligible self-joins, `LLM_BIO_CHAT_IDS` permits a four-second check of selected commercial phrases and a masked contact marker. An explicit sale requires product and contact instructions. Recruiting suppliers also requires a current human confirmation of the exact destination or two other distinct accounts with matching join destinations and valid human outcomes in the confirmation pool.
- **Attachments.** `LLM_MEDIA_CHAT_IDS` allows one top-level photo, video, video note, audio track, voice message, supported animation or image document. The bot skips protected posts, oversized files, and unsupported formats. It limits files to 8 MiB and reported audio or video duration to 120 seconds. Two downloads and assessments can be in flight at once. A download has four seconds. The bot checks the sender's current role before sending the bytes to Google. An unconfirmed media hit can open a review in Assist. It cannot count as a previous text offense.
- **Permanent action.** `LLM_BAN_CHAT_IDS` requires Assist and Enforce. The Gemini score must meet the higher of 0.98 and the configured delete cut. That floor does not measure accuracy. The bot also requires the profile evidence above, an explicit sale with a visible order or contact route, or a captionless media repeat that a human confirmed for another account. Post-based bans require a recorded join, New tenure and fewer than three clean messages. The bot excludes forwards, quotes, code and bot-mediated posts from this escalation. A ban revokes messages. Unbanning cannot restore them.

**Headquarters review.** In groups with the permanent-action policy enabled, unresolved promotions go to `ADMIN_CHAT_ID` without an automatic deletion or temporary mute. This replaces the ordinary delete-and-mute tiers for those groups. Already confirmed bans remain in effect. A fallback provider cannot authorize a permanent ban. Eligible media that cannot be assessed because of download, capacity or model failures also goes to review after a live role check.

A suspicious bio can pause the direct join for a headquarters decision. Only a current moderator of the source group can act on the matching card. If the card cannot be delivered, the review quota is full or the decision expires, the bot resumes PoW. It does not charge a verification failure for the review wait. The local denylist still works independently.

Only human feedback can supply new confirmation evidence. The bot matches chat-keyed hashes across the configured pool and checks reversals before using them. The local learner does not change Gemini's weights.

**Guards.** Verdicts are cached (spam for 7 days, clean for 1 day). Ordinary text can reuse a similar body's spam verdict below the delete cut. Profile, media and permanent-action assessments require exact, group-specific cache matches that include sender context. A circuit breaker opens for 10 minutes after 5 consecutive failures. `LLM_DAILY_CALLS` limits calls per UTC day. Each call has the `LLM_TIMEOUT_MS` deadline. At the default 1,500 ms per call, an ordinary text assessment allows 3.25 s with a configured fallback or 1.75 s without one.

**Fallback.** The fallback provider is asked only when the primary timed out, failed in transport, answered 5xx or 429, or has its breaker open. Refusals, malformed answers, other 4xx and an exhausted budget never reach it. The fallback uses its own default cuts.

**Decision 2 calibration and ablation (2026-12-16).** All 341 examples were scored once with four questions and once without `spam_level`. All 682 calls succeeded. The final scores matched on every pair. Dropping the fourth question saved 294 input tokens per call (21.14% overall). OpenAI was not retested.

The 113 development items yielded a delete cut of 0.7942142, the lowest ad score above all development hard negatives. On the test and supplemental sets, 89 of 89 ads reached that cut, up from 87 at 0.92. Both settings sent all 89 to review or above and flagged none of 129 hard negatives. The review cut stayed at 0.60 because lowering it did not improve recall. Across all 20 unlabeled gray cases, 6 reached the new delete cut, up from 5. These counts measure thresholds before the bot's other checks. The evaluation reused earlier data and informed threshold selection.

**Historical evaluation with Gemini Decision 1 and OpenAI** (341 items per provider, one call each, no refusals, safety blocks or errors). The held-out set contained 89 ads and 129 hard negatives.

- OpenAI Decisions at 0.72 / 0.60 flagged all 89 ads for review and 88 for deletion, including every prompt-injection ad. No hard negatives reached either cut.
- Gemini Decision 1 at 0.92 / 0.60 flagged all 89 ads at both tiers and no hard negatives. The difference between providers was not statistically significant (McNemar p = 1.0).
- Latency: p50 about 255 to 270 ms, p95 about 300 to 350 ms (one Gemini outlier at 8.1 s; OpenAI's maximum was 1.5 s).
- Cost at USD 0.10 per million input tokens: about USD 0.12 (OpenAI) and 0.14 (Gemini) per 1,000 judged messages.

The evaluation used newcomer messages only (2 hours since joining, 1 message), so automatic deletes were measured for newcomers only. The items were synthetic apart from 3 real samples. OpenAI deleted 6 of 20 unlabelled gray "spare X, DM me" posts (Gemini Decision 1 deleted 2 of 20).

The prompt is written for a Chinese-language group about AI tools and APIs, where talk about keys and quotas is on topic. Other communities should adapt `src/judge/prompt.rs`.

**Tell your members.** With the decision AI on, the text of some newcomer messages is sent to OpenAI or Google for classification. Say so in the group rules or a pinned message, and check that it fits your community's privacy expectations.
