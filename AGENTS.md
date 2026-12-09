# AGENTS.md

Shared instructions for every coding agent working in this repository: Codex, Claude Code, Antigravity and any other
tool that reads `AGENTS.md`. `CLAUDE.md` only imports this file, so edit the rules here.

If an `AGENTS.local.md` exists at the repository root, read it as well. It holds one checkout's machine-specific notes
and stays out of git, for example through `.git/info/exclude`.

## What this is

zeta-gate (crate `zeta-gate-bot`, library `zeta_gate`, binary `zeta-gate`) protects Telegram supergroups from ad
accounts in one small Rust process:

1. **Join gate.** New members stay muted until they pass a self-hosted [Cap](https://github.com/tiagozip/cap) proof of
   work inside a Telegram Mini App.
2. **Post-join moderation.** Every later message and edit is scored. The bot can ban, delete and mute, or post a
   review card to a private admin chat.

Bot messages and pages are in Traditional Chinese (zh-TW). `README.md` and `docs/overview.md` describe the features.
`docs/` is the reference for configuration, moderation tiers, the decision AI, the pattern learner, the attack lab and
stored data.

## Commands

The toolchain is pinned to Rust 1.99.1, edition 2024 (`rust-toolchain.toml`). `rustfmt.toml` sets `max_width = 120`.
The only Cargo feature is `lab`, so `--all-features` and `--features lab` are the same.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features                                        # full suite, doc-tests included
cargo test --test spam_gate --test moderation_gate -- --nocapture # corpus gates with tier tables
cargo test --all-features --test moderation_bot post_leave       # one integration file, filtered by test name
cargo test --all-features --lib spam::                           # unit tests of one module
cargo llvm-cov --all-features                                    # coverage, needs cargo-llvm-cov
```

- Several integration tests compile only with `lab`: plain `cargo test` silently skips them.
- `tests/moderation_bot.rs`, `tests/moderation_observer.rs` and `tests/moderation_registry.rs` pull in submodules from
  directories of the same name.
- **Corpus gates.** Compare the `spam_gate` and `moderation_gate` output before and after a scoring change. The
  confirmed-spam detection count must not drop, and the hard negatives must keep zero enforcement hits.
- **Local runs.** Use `docker compose up -d --build` for the full stack. The attack lab runs as
  `cargo run --features lab --bin zeta-gate-lab -- --port 8090 --open`. It needs a local capd; see `lab/README.md`.
  The lab binds `127.0.0.1` only and refuses to start when `BOT_TOKEN` is set.

## Architecture

**Process wiring.** `src/main.rs` builds a current-thread Tokio runtime with at most 4 blocking threads. `app::run`
(`src/app.rs`) wires the parts together:

- `Settings`, from process environment only (`src/config.rs`). The binary never reads `.env`.
- The SQLite handle and the capd client.
- The Telegram client and the `Verifier`.
- The `Dispatcher`, with optional workers for the decision AI, the learner and profile lookups.
- The axum router.

One process long-polls Telegram and serves the web app.

**Test seams.** Telegram goes through the `tg::TelegramApi` trait. `tg::testing::FakeTelegram` is the in-memory
implementation used by tests and the lab. Time goes through the `clock::Clock` trait. Prefer these seams over new
mocks.

**Database.**

- `db::Db` is one SQLite worker connection shared by cloned handles.
- `db/migrate.rs` applies schema v1–v4. It also recognises and upgrades the legacy Python bot schema, which
  `tests/db_compat.rs` and `tests/fixtures/python-legacy.db` cover.
- `db/learner.rs::migrate` adds v5–v9 afterwards. A failure there only logs a warning.
- Existing databases upgrade in place. Keep migrations additive and idempotent (`IF NOT EXISTS`, `has_column`
  checks). Never drop or rewrite existing tables or columns.

**Update routing.** `tg/poll.rs` runs update handlers concurrently. `bot::Dispatcher::dispatch`
(`src/bot/dispatch.rs`) routes by update kind. Callback buttons are routed by data prefix:

| Prefix | Button |
|---|---|
| `g:` | Gate prompt |
| `k:` | Kick |
| `ub:` | Unban |
| `mc:` | Moderation card |
| `pd:` | Probe |
| `pt:` | Profile test |
| `sw:` | Sweep |
| `lv:` `ls:` `la:` `lw:` | Learner |
| `jr:` | Join-rule approval and disable |
| `ju:` | Join-rule ban notice unban |
| `jb:` | Join-rule bulk unban, either the last 24 hours or a specific raid |
| `jp:` | Join-rule appeal unban |
| `jx:` | Ambiguous join-rule ban review: Ban or Release |

A new button needs its own unused prefix.

**Join gate.**

| Module | Role |
|---|---|
| `bot/join.rs` | Entry from Telegram |
| `gate/verifier.rs` | Session lifecycle and Telegram side effects |
| `gate/tgauth.rs` | Mini App `initData` signature |
| `gate/capd.rs` | capd bootstrap, proxy and siteverify |
| `gate/policy.rs` | Verdict rules, pure functions |
| `gate/permissions.rs` | Mutes and probation; refused permission changes are queued in SQLite and retried |

`web/` serves the Mini App and the same-origin Cap proxy. The Mini App files in `static/` are embedded with
rust-embed. capd and Valkey are never exposed to the internet.

**Moderation pipeline.**

1. `bot/cards.rs::observe_moderation` takes the per-chat, per-user lock `verifier.user_lock`. Under that lock it
   skips admins and members who are still verifying.
2. `moderation::Moderation::observe_authored` calls `spam::prepare_with_origin`, which normalises the text.
3. It loads a registry snapshot (`db/registry.rs`) and runs `spam::analyze`, which returns a score and reasons.
4. `moderation::decision::decide` turns the analysis and the sender's tenure into an `Action`: none, review,
   delete-and-mute, or ban.
5. `Action::enforced` checks the chat's mode. `enforce` carries out delete-and-mute and ban, and `confirmed` carries
   out ban only. `shadow` and `off` carry out nothing.
6. The case is recorded, and the bot layer applies the action and posts the admin cards.

`src/spam/` is pure: it has no Telegram or database access. Keep it that way, because the corpus gates call it
directly.

**Optional AI.**

- The decision AI (`judge/`) guards every provider call with a cache, a breaker, a daily budget and a timeout.
- The pattern learner is `learner/`, `learner_features.rs` and `feature_rules.rs`.
- The decision AI cannot ban by itself. Learned message rules can open review cards. Per
  [ADR 0001](docs/adr/0001-learned-join-rules-may-ban.md), active learned join rules can ban at a gated direct join
  in Enforce or Confirmed mode when the configured admin chat differs from the source group. Automatic activation
  requires moderator-removal evidence and zero known control matches. Admins, members added by admins, approved
  members, Veterans, members with at least three clean messages, and previous direct verification passers in the
  same chat are exempt. A human legitimacy decision or unban suspends the matching rules.
- Learner storage holds flags, buckets and chat-keyed HMACs, never raw names, bios or message text. See
  `docs/pattern-learner.md` and `docs/privacy.md`.

**Text and docs.**

- Every user-facing zh-TW string is in `src/bot/texts.rs`, as Telegram HTML.
- Docs come in pairs: `README.md` with `README.zh-TW.md`, and `docs/*.md` with `docs/zh-TW/*.md`. Change both sides
  together.

**Data files.** `data/lexicon.toml` is the ad lexicon. `data/learner_hard_negatives.txt` holds legitimate text the
learner must never match. `tests/fixtures/spam_corpus.jsonl` is the labelled corpus.

**Docker build.** `.dockerignore` is an allowlist: `Cargo.toml`, `Cargo.lock`, `build.rs`, `src`, `static` and `data`.
A new build input outside these must be added there. The runtime image is distroless, with no shell or curl, so the
container healthcheck runs `zeta-gate healthcheck`.

## Private data stays out of git

This repository is public. Never put real data into any tracked file, test, fixture, doc, comment, commit message,
branch name, tag, pull request or release note. Do not put it into prompts for other agents or LLM APIs either.

### Never commit

- **Telegram identities.** Real chat, group, channel and user IDs, the admin and test chats included. Also usernames,
  display names, group titles, invite links, and message text or screenshots from real groups.
- **Databases and their sidecars.** `gate.db` or any other `*.db`, `*.db-wal`, `*.db-shm`, `*.sqlite*`, backups,
  dumps, exported chats and logs.
- **Secrets.** Bot tokens, `CAP_ADMIN_KEY`, OpenAI and Gemini keys, and hosting, DNS or storage credentials. Only
  `.env.example` with placeholders is tracked.
- **Deployment details.** Hostnames, server addresses, internal subnets, and project, app or deployment IDs.
- **Local machine details.** Absolute paths containing a user name, and personal email addresses.
- **Real seller handles and links seen in live groups.** This covers every disguise: fullwidth, zero-width, homoglyph
  or spaced-out forms. Corpus samples use invented handles.

### Use these fakes

| Kind | Fake values already used in the repo |
|---|---|
| Supergroup IDs | `-1001234567890`, `-1001234567891`, `-1002345678901`, `-1003456789012`, `-1009876543210`, `-1000000123456`; short forms such as `-100111` in examples |
| User IDs | Small synthetic numbers such as `1000001`–`1000009` or `42` |
| Names | `Example Group`, `example_seller`, `veteran_user`, `alice` |
| Domains and email | `example.com`, `example.org`, `*.example`, `user@example.com` |
| IP addresses | `192.0.2.0/24`, `198.51.100.0/24`, `203.0.113.0/24`, `2001:db8::/32`; `10.0.1.0/24` as a private example |
| Secrets | `123456:replace-me`, `replace-me-with-a-long-random-key` |
| Phone | `+886900000000` |

- **New fake supergroup IDs.** The pattern check below lets through only the full-length IDs in this table and
  `-100987654321`. To add a fake, add it both here and to the check's lookahead.
- **SQLite fixtures** such as `tests/fixtures/python-legacy.db` are built from scratch with fake values. Never copy,
  trim or "anonymise" a real database.

### Check before every commit

Run these from the repository root, after `git add`. A new file is scanned only once it is staged.

**1. Staged data files.** This must print nothing, unless it lists a synthetic fixture you have opened read-only and
checked table by table:

```bash
git diff --cached --name-only --diff-filter=ACMR -- '*.db' '*.db-*' '*.sqlite*' '*.env' '*.env.*' ':!*.env.example' '*.log' '*.bundle' '*.tar' '*.local'
```

**2. Identifier and secret patterns** over the whole staged tree. This must print nothing:

```bash
git grep --cached -n -I -P -e '-100(?!1234567890|1234567891|2345678901|3456789012|0000123456|9876543210|987654321\b)[0-9]{9,10}\b' -e '\b[0-9]{8,10}:[A-Za-z0-9_-]{35}\b' -e '\b(sk-[A-Za-z0-9_-]{20,}|AIza[0-9A-Za-z_-]{35})' -e 'BEGIN [A-Z ]*PRIVATE KEY' -e '[A-Za-z]:\x5cUsers\x5c|\x2f(home|Users)\x2f[A-Za-z_]' -e '[A-Za-z0-9._%+-]+@(?!(?:[A-Za-z0-9-]+\.)*example\b|t\.me\b|users\.noreply\.github\.com\b)[A-Za-z0-9-]+\.[A-Za-z]{2,}' -e '(?i)(secret|token|api[_-]?key|password)[\x22\x27]?\s*[=:]\s*[\x22\x27]?[A-Za-z0-9/+_.-]{24,}' -- . ':!src/spam/public_suffix_list.dat'
```

**3. Your own denylist, if you keep one.** Real values from your deployment, such as group IDs and names, admin and
test IDs, or seller handles, cannot be told apart from fakes by a pattern. Keep them in a file outside the
repository and scan for them. This must print nothing:

```bash
git grep --cached -n -I -i -F -f <path-to-denylist>
```

Put one fixed string per line, in UTF-8 without a BOM. Never leave a blank line in the file, because an empty pattern
matches every line. Never print or copy its contents.

**4. Read the staged diff** (`git diff --cached`). Patterns cannot catch everything: user IDs, CJK names, homoglyph
handles, pasted message text, and images.

**5. Commit metadata.** Check the commit message and the branch name for real data too.

**Running the checks.**

- Steps 1–3 behave the same in PowerShell 7, Windows PowerShell 5.1 and Bash.
- `git grep` exits with 1 and no output when nothing matches; exit 1 here means clean.
- Do not swap the hex escapes `\x5c`, `\x2f`, `\x22` and `\x27` for literal characters. Git Bash rewrites
  backslashes and slashes in arguments, and Windows PowerShell 5.1 strips double quotes from native arguments.
- `src/spam/public_suffix_list.dat` is excluded because it is an upstream list full of registry contact addresses.

### If a check finds something

1. **Staged only.** Unstage it (`git restore --staged <path>`) and replace it with a fake.
2. **Already in a local commit.** Amend or rewrite that commit before anything is pushed.
3. **Already pushed.** Stop. Do not push a follow-up "fix" commit, because the data stays in history. Tell the
   maintainers: leaked credentials must be rotated, and the history must be rewritten.

## Git

- Branch from `main` with a `feat/`, `fix/` or `dev/` prefix. Use lowercase letters, digits, `-` and `/`.
- Write Conventional Commits.
- Every commit passes the checks above.

## Agent skills

The files in `docs/agents/` configure the engineering skills for agents. They are English only and have no
`docs/zh-TW/` pair.

### Issue tracker

Issues live in this repository's GitHub Issues, handled with the `gh` CLI. The repository is public, so issues are
public too. See `docs/agents/issue-tracker.md`.

### Triage labels

The five default triage labels, each named after its role. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `GLOSSARY.md` and `docs/adr/` at the repository root. See `docs/agents/domain.md`.
