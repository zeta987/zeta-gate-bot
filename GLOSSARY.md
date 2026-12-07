# zeta-gate

A bot that keeps ad accounts out of Telegram supergroups: a join gate first, then moderation of every later message.

## Join gate

**Gate**:
The check a new member must pass before they may speak in a group.
_Avoid_: captcha, verification bot

**Verification timeout**:
A gate session that ends because the member did not pass in time.
_Avoid_: expiry, verification failure

**Unstarted timeout**:
A verification timeout in which the member never started verification: they opened neither the bot conversation nor the verification page.
_Avoid_: unopened timeout, silent timeout

**Raid mode**:
A temporary state of one group in which joins arrive faster than the gate can serve, so the gate stops prompting and removes new joiners silently.
_Avoid_: anti-flood, lockdown

**Verification rejection**:
A gate session that ends because the member's proof or the gate policy was explicitly rejected.
_Avoid_: failed verification

## Members and admin decisions

**Trusted member**:
An approved member, a Veteran, or a member with at least three clean messages.
_Avoid_: regular, old member

**Moderator removal**:
A member's removal decided by a human admin, whether through the gate prompt, a `/kick` reply or Telegram's own ban.
_Avoid_: manual kick, admin kick

## Learning

**Learned rule**:
A rule the pattern learner proposed and an admin approved.
_Avoid_: auto rule, AI rule

**Join rule**:
A learned rule judged on a member's traits at the moment they join, before any gate prompt.
_Avoid_: entry filter, pre-ban rule

**Shadow**:
The state in which a learned rule records the hits it would have had and takes no action.
_Avoid_: dry run, test mode

**Evidence group**:
One kind of positive example the learner counts separately, such as moderator removals, verification rejections, unstarted timeouts or raid joiners.
_Avoid_: cohort, label source

**Anchor**:
An account trait that on its own points to advertising behaviour or to evidence, such as an ad destination in the bio or an avatar shared with removed accounts.
_Avoid_: strong signal

**Modifier**:
A profile trait that only narrows a rule, such as Premium, name script or a missing username.
_Avoid_: weak signal
