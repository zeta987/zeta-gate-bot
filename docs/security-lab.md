# Security testing

English · [正體中文](zh-TW/security-lab.md) · [README](../README.md)

`zeta-gate-lab` runs the real gate (router, verifier, SQLite schema, capd client) with an in-memory fake Telegram client. It plays an attacker who already holds a signed Mini App launch URL, as an MTProto userbot can obtain one, so you can point any browser or automation tool straight at the verification page and read the verdict back.

**Local only.** The lab binds `127.0.0.1` and nothing else. It refuses to start when `BOT_TOKEN` is set in any form, never loads `.env`, signs `initData` with a fresh random token per run and makes no Bot API calls (the page still loads `telegram-web-app.js` from telegram.org). Use it only against your own deployment and a capd you run for the lab: it creates or updates its own site key (`attack-lab-prod`, `attack-lab-open` or `--key-name`). Its database lives in a new temporary directory that is kept after exit; the path is logged.

```bash
docker network create dokploy-network            # once, on a host without Dokploy
export CAP_ADMIN_KEY="$(openssl rand -hex 24)"
docker compose -p zeta-gate-lab -f cap-compose.yml up -d
export CAP_INTERNAL_URL=http://127.0.0.1:13000
cargo run --features lab --bin zeta-gate-lab -- --port 8090 --open
```

The lab prints `LAB_READY port=<port>` on stdout when it is ready, and exits within about 15 s if capd is unreachable. It uses the production defaults except `VERIFY_TIMEOUT=900` and `TRUST_CLOUDFLARE=false`.

| Option | Effect |
|---|---|
| `--port <port>` | Port on `127.0.0.1`, default 8090; `0` picks a free port. |
| `--open` | Turns off the gate's per-IP and per-session limits and the farm rule (route-wide ceilings stay), and raises capd's per-IP limit on the lab key to 10,000 requests per 5 s, so capd's own checks decide. |
| `--legacy-markers` | Fails only on the original six prefixes (`cdp_`, `stealth_descriptors`, `attach_shadow_patched`, `document_intercepted`, `html_automation_attr`, `agent:`), without the behaviour markers. |
| `--key-name <name>` | capd site key name. |

Endpoints, in addition to the gate routes:

- `POST /lab/session` with an optional body `{"platform": "tdesktop", "user_id": 123456}` (default platform `android`, random user) returns `{"sid", "url", "initData", "user_id"}`. Open `url` in the browser under test; it carries `#tgWebAppData=…` as a Telegram client launch would. The `initData` is valid for 10 minutes, the session for 15.
- `GET /lab/result?sid=<sid>` returns `{"status", "reason", "flags", "attempts", "challenges"}`.

**Control experiment.** `lab/extension-clicker/` is an unpacked Manifest V3 extension whose isolated-world content script clicks the Cap widget: no CDP, no automation flags, no injected page scripts. `lab/examples/run_ext.py` (Python 3.10+, standard library only) runs repeated trials with a fresh browser profile each and prints one JSON line per trial. Run it once with `--legacy-markers` and once without: with only the original six prefixes the clicker is expected to pass while capd reports `bh_untrusted_activation` and `behavior:automated`; with the built-in list the same trial should fail with reason `risk:bh_untrusted_activation,behavior:automated`. These are expectations, not guarantees. Run the trials against your own capd version and settings and compare the `flags`. See [`lab/README.md`](../lab/README.md) for details.
