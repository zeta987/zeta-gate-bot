# zeta-gate attack lab

A local harness for red-teaming **your own** zeta-gate deployment. `zeta-gate-lab` runs the real
verification web app (the same router, verifier, SQLite schema and capd client as the bot) with a
fake in-memory Telegram client, and adds two endpoints that mint signed Mini App sessions.

It plays an attacker who already holds a signed Mini App launch URL, as an MTProto userbot can
obtain one. You can point any browser or automation tool straight at the verification page and
read the gate's verdict back, with no Telegram account, group or bot involved.

## Safety notes

- **Local only.** The lab binds `127.0.0.1` and nothing else. Do not expose it, port-forward it,
  put it behind a proxy or deploy it. It is a test tool, not a service.
- **Your own deployment only.** Use it to test the gate code you run, against a capd you run
  yourself. Do not aim automation at other people's gates, groups or Telegram accounts.
- **No Telegram traffic from the lab.** It refuses to start when `BOT_TOKEN` is set, in any form,
  and it never loads `.env`. Each run signs initData with a fresh random bot token, and every Bot
  API call goes to an in-memory fake. The verification page still loads `telegram-web-app.js` from
  telegram.org in the browser, as it does in production.
- **Use a separate capd.** On startup the lab logs in to capd with `CAP_ADMIN_KEY`, applies the
  same instance settings as the bot and creates or updates its own site key (`attack-lab-prod`,
  `attack-lab-open` or `--key-name`). Run a local capd for the lab instead of pointing it at
  production.
- **Lab data stays on disk.** The session database lives in a new directory under the system temp
  directory. Its path is logged at startup and the directory is kept after exit, so delete it when
  you are done.

## 1. Start a local capd

The repository's `cap-compose.yml` runs capd (`tiago2/cap:4.0.23`) and Valkey from prebuilt images.
It publishes capd on `127.0.0.1:13000` and joins the external `dokploy-network`, so create that
network once on a machine without Dokploy.

```bash
docker network create dokploy-network            # once
export CAP_ADMIN_KEY="$(openssl rand -hex 24)"   # at least 12 characters
docker compose -p zeta-gate-lab -f cap-compose.yml up -d
curl http://127.0.0.1:13000/health               # {"status":"ok"}
```

PowerShell:

```powershell
docker network create dokploy-network
$env:CAP_ADMIN_KEY = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(24))
docker compose -p zeta-gate-lab -f cap-compose.yml up -d
```

The capd dashboard is at <http://127.0.0.1:13000> (log in with `CAP_ADMIN_KEY`). Stop with
`docker compose -p zeta-gate-lab -f cap-compose.yml down`, and add `-v` to drop its data.

## 2. Run the lab

The lab reads only these variables:

| Variable | Meaning |
|---|---|
| `CAP_ADMIN_KEY` | Required. The admin key of your local capd. |
| `CAP_INTERNAL_URL` | capd base URL, default `http://127.0.0.1:3300`. With `cap-compose.yml` use `http://127.0.0.1:13000`. |
| `BOT_TOKEN` | Must not be set. The lab exits if it is. |
| `RUST_LOG` | Log filter, default `zeta_gate=info,zeta_gate_lab=info`. |

```bash
export CAP_INTERNAL_URL=http://127.0.0.1:13000
cargo run --features lab --bin zeta-gate-lab -- --port 8090 --open
```

| Option | Effect |
|---|---|
| `--port <port>` | Port on `127.0.0.1`, default 8090. `0` picks a free port. |
| `--open` | Lets capd's own checks decide by switching off the gate's per-IP and per-session rate limits and the per-IP farm rule (`IP_MAX_USERS_PER_HOUR`). The route-wide safety ceilings of at least 250 requests per second stay on. It also raises capd's per-IP rate limit on the lab key to 10000 requests per 5 seconds, because every lab client reaches capd as `127.0.0.1`. |
| `--legacy-markers` | Fails only on the marker prefixes of the original Python bot: `cdp_`, `stealth_descriptors`, `attach_shadow_patched`, `document_intercepted`, `html_automation_attr` and `agent:`. Without it the current built-in list (`DEFAULT_FAIL_PREFIXES` in `src/config.rs`) applies, which also fails `bh_untrusted_activation`, `bh_hidden_activation`, `bh_replayed`, `bh_malformed`, `behavior:automated` and `behavior:no_interaction`. |
| `--key-name <name>` | capd site key name, default `attack-lab-open` with `--open` and `attack-lab-prod` without. |

Without `--open` the lab keeps the production limits, so every client on `127.0.0.1` shares one
rate-limit bucket and the fifth distinct account within an hour goes to review. Everything else
uses the bot's production defaults, except `VERIFY_TIMEOUT=900` and `TRUST_CLOUDFLARE=false`. The
lab ignores the bot's other environment variables.

Once it accepts requests the lab prints exactly one line on stdout:

```text
LAB_READY port=8090
```

Logs go to stderr. Each completed verification logs a `cap verdict` line with the outcome, the
reason and every marker capd reported. If capd is unreachable the lab exits within about 15 seconds.

## 3. Endpoints

The lab serves the real gate routes (`/v`, `/api/session`, `/api/complete`, `/api/review`,
`/api/state`, `/cap/<pt>/challenge`, `/cap/<pt>/redeem`, `/cap-assets/<file>`, `/healthz`) plus:

### `POST /lab/session`

Body (optional, JSON object): `{"platform": "tdesktop", "user_id": 123456}`. An empty body uses
platform `android` and a random user id. It creates a pending direct verification for that user in
a fixed lab chat and returns the launch URL a Telegram client would open:

```json
{
  "sid": "<24 characters>",
  "url": "http://127.0.0.1:8090/v?sid=<sid>#tgWebAppData=<initData>&tgWebAppVersion=9.6&tgWebAppPlatform=tdesktop&tgWebAppThemeParams=%7B%7D",
  "initData": "user=...&auth_date=...&query_id=...&hash=...",
  "user_id": 123456
}
```

Open `url` in the browser under test, or post `{"sid", "initData"}` to `/api/session` yourself.
The initData is valid for 10 minutes and the session for 15 minutes.

### `GET /lab/result?sid=<sid>`

```json
{"status": "failed", "reason": "risk:bh_untrusted_activation,behavior:automated",
 "flags": ["bh_untrusted_activation", "behavior:automated"], "attempts": 1, "challenges": 1}
```

`status` is `pending`, `passed`, `failed`, `review` or `expired`. `reason` is `cap_ok` for a pass,
`risk:<markers>` for a marker failure, `ip_users:<n>` for the farm rule, `cap_failed:<error>` when
the last allowed Cap attempt is rejected (earlier rejections leave the session `pending` with a
higher `attempts`) or `timeout` for an expired session. `flags` lists every marker from
siteverify. An unknown sid returns `404 {"error": "no such session"}`.

## 4. Control experiment: the extension clicker

`extension-clicker/` is an unpacked Manifest V3 extension. Its isolated-world content script waits
for the Cap widget on `http://127.0.0.1/*` and clicks it after a short random delay. Driven from a
normal headed Chromium, it involves no CDP, no automation flags and no injected page scripts. That
makes it a control for "markerless" automation, which only behavioural signals can catch.

`examples/run_ext.py` (Python 3.10+, standard library only) runs the trials. Point `CHROMIUM` at a
Chromium build that honours `--load-extension`, such as Chromium, Chrome for Testing or
Playwright's bundled Chromium. Recent branded Google Chrome releases may no longer honour it.

```bash
# terminal 1
cargo run --features lab --bin zeta-gate-lab -- --port 8090 --legacy-markers
# terminal 2
CHROMIUM=/path/to/chromium python3 lab/examples/run_ext.py --port 8090 --trials 10
```

Each trial mints a fresh session, starts Chromium with a fresh temporary profile and the extension,
waits up to `--timeout` seconds (default 90) for a decision, deletes the profile and prints one
JSON line. The values below only illustrate the shape:

```json
{"trial": 0, "secs": 7.5, "status": "passed", "reason": "cap_ok", "flags": ["bh_untrusted_activation", "behavior:automated"], "attempts": 1, "challenges": 1}
```

Repeat without `--legacy-markers` to compare. Earlier trials recorded the
clicker passing under the old marker list while capd reported `bh_untrusted_activation` and
`behavior:automated`. The current built-in list fails exactly those markers, so the same trial
should end `failed` with reason `risk:bh_untrusted_activation,behavior:automated`. These are the
recorded expectations, not guarantees: run the trials yourself against your own capd version and
settings, and compare the `flags`.

To reproduce a wider red-team matrix, give every tool and configuration its own fresh session and
profile. Record the JSON from `/lab/result` together with the tool, its version and the lab flags,
and keep the run against `127.0.0.1`.
