---
status: accepted
---

# Learned join rules may ban at join

Most ad accounts join, never post and never start verification. Learned rules that only look at messages never see them, so the gate keeps showing prompts while the same patterns return. We decided that a learned rule may act when a member joins: an active join rule bans a matching joiner before any gate prompt, in every moderated group, and posts an admin notice with an unban button. This reverses the earlier boundary that learned rules only open review cards, so `AGENTS.md` must change with it.

## Considered Options

- **Join-request mode.** Unverified accounts would never appear in the group, but every member's way of joining would change. Rejected: the bot should admit people automatically without that change.
- **Review-only learning.** Rejected: admins would keep doing removals the bot could learn.
- **Owner approval for every rule.** Rejected: approval is not the bottleneck, and the owner wants the learning cycle automatic. The owner may still approve early or disable at any time.

## Consequences

- **Allowed traits.** A join rule uses only traits known at join. It may consist of modifiers alone only with at least three traits.
- **Shadow first.** The learner mines hourly, and a qualifying proposal enters shadow on its own.
- **Activation.** A rule activates on its own only after all of these:
  - at least 72 hours of shadow;
  - at least 10 would-be hits;
  - at least 5 matching accounts that a moderator removed;
  - zero hits among at least 30 people who passed verification, plus the trusted controls.
- **Control scarcity.** Real people who pass verification are scarce, so controls include passers who never post, over 30 days. Even so, zero hits among 30 passers bounds the miss rate only near 10%.
- **Safety nets.** Because of that bound, the design adds:
  - a 10% holdout that goes through the normal gate, where one pass suspends the rule;
  - a spike breaker;
  - bulk unban, with a short rejoin exemption;
  - an appeal through the bot's private chat;
  - suspension on the first unban or legitimate outcome.
- **No self-training.** Accounts banned by a join rule never count as positive examples.

## Amendments (2026-12-08, before the first deploy)

- **Activation control floor.** It counts only people who passed verification: at least 30 distinct passers, each at least 24 hours past the pass and with the rule's traits known. Trusted members and flagged passers can still veto, but they never count toward the floor.
- **Where rules ban.** Join rules ban only where a separate admin chat exists. A group that is its own admin chat only observes.
- **Holdout assignment.** It is one stable assignment per account and group, shared by all rules. A holdout pass moves every rule that matched that account back to shadow. Such a rule returns to active only if a human moderator removes that account within 24 hours; otherwise it is suspended.
- **After a release.** A released member is exempt from every join rule in that group for 24 hours. A suspended rule can be sent back to shadow, which starts a fresh observation.
- **During a raid.** Rule bans count toward a per-rule raid ceiling that suspends the rule. Per-ban admin notices are replaced by the raid summary.

## Amendment (2026-12-09)

When Telegram may have applied a learned join-rule ban, the bot makes no further automatic ban attempt for that join
and leaves any verification mute in place. A source-group administrator can choose Ban or Release in the configured
admin review chat. Ban is attributed to that administrator. Release restores permissions the bot still owns, lifts
an applicable permanent ban, suspends matching rules for the current observation period, and grants the existing
24-hour exemption.

## Amendment for group-specific emoji rules

The fixed 20 baseline and 30 mature passer minimums still apply to pooled rules. Exact name emoji
and status rules draw controls from one group, where the entire 30-day population can be smaller
than those minimums. After 72 continuous hours of observations, these rules use
[activity-based thresholds](../pattern-learner.md#activity-based-thresholds) of 10–20 baseline
accounts and 8–30 mature passers. Gaps restore the fixed minimums. The smaller samples provide
less evidence, so every full baseline match vetoes the rule, early approval is unavailable, and
the bot rechecks eligibility before each ban. The five trusted controls, human removals, shadow
requirements, holdout and release protections remain in force.
