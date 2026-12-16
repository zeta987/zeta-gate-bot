# Decision AI

English · [正體中文](zh-TW/decision-ai.md) · [README](../README.md)

The decision AI is optional and **off by default**. When enabled, it gives a second opinion on borderline messages from young senders. It never causes a ban, and when it fails in any way, the rules decide alone.

By default, Gemini Decision 2 handles the request first. OpenAI Decisions is the fallback. See [configuration](configuration.md#decision-ai) for overrides and single-provider setups.

| Provider | Endpoint | Model | Default cuts (delete / review) |
|---|---|---|---|
| Gemini Decisions | `https://generativelanguage.googleapis.com/v1beta/decisions` | `gemini-decision-2` | 0.7942142 / 0.60 |
| OpenAI Decisions | `https://api.openai.com/v1/decisions` | `gpt-6-luna` | 0.72 / 0.60 |

Both providers ask about commercial offers, contact redirects and intent (6 choices). Only OpenAI also requests `spam_level`. The spam probability is `min(p(commercial_offer), p(contact_redirect), P(ad_or_resale) + P(scam_or_phishing))`.

**Upgrading from Decision 1.** Clear any old threshold overrides to use the new defaults. Cache keys distinguish both the model and its question set. As [Google's migration guide](https://aistudio.google.com/docs/decisions-api#calibration-migration) recommends, validate the cuts on labeled traffic. Use `LLM_MODE=shadow` to compare verdicts with moderator decisions before enabling `assist`.

**When it is asked.** For young senders only, when the score is 3 to 7, when there is provisional campaign evidence, or when an edit introduced new content.

**What is sent.** The normalised message text (case-folded, Traditional Chinese converted to Simplified, at most 1,000 characters), the previous text of an edited message that was flagged, up to 20 extracted handles and links, the whole hours since the sender joined and their clean-message count. User ids, names and chat titles are never sent. The prompt tells the model to treat all of this as data and ignore any instructions inside it.

**Modes.**

- `shadow`: the AI is called (calls count toward the budget), and its verdict is attached to the case as evidence on the card only.
- `assist` can raise a Review with promotional content to delete and mute for 1 day at the delete cut. A 1-day delete without campaign evidence drops back to Review below the review cut. A refusal or safety block turns "no action" into Review. Warning context prevents tier changes. The originating group must be in `enforce` mode for the AI's delete and mute to execute, whether set through `MODERATION_MODE` or `MODERATION_MODE_OVERRIDES`.

**Guards.** Verdicts are cached (spam for 7 days, clean for 1 day). A near-duplicate that differs only in its last line can reuse a spam verdict, capped below the delete cut. A circuit breaker opens for 10 minutes after 5 consecutive failures, `LLM_DAILY_CALLS` limits calls per UTC day, and each call has the `LLM_TIMEOUT_MS` deadline. At the default 1,500 ms per call, the assessment deadline is 3.25 s with a configured fallback or 1.75 s without one.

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
