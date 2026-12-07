# Deployment

English · [正體中文](zh-TW/deployment.md) · [README](../README.md)

zeta-gate runs as two services:

| Service | Contents |
|---|---|
| Bot | The `zeta-gate` image built from `Dockerfile`, with a volume on `/data` and HTTPS in front of port 8080 |
| Cap | capd (`tiago2/cap:4.0.23`) and Valkey (`valkey/valkey:9-alpine`) from prebuilt images, reachable by the bot over a private network only |

## Any Docker host

`docker-compose.yml` (see Quick start) runs both on one host. To run the image yourself:

```bash
docker build -t zeta-gate .
docker run -d --env-file .env -v zeta-gate-data:/data -p 127.0.0.1:8080:8080 zeta-gate
```

The container must reach capd at `CAP_INTERNAL_URL`, so put it on the same Docker network as capd.

About the image:

- Built with cargo-chef on `rust:1.99.1-slim-trixie`; the runtime is `gcr.io/distroless/cc-debian13:nonroot` (no shell, no package manager), running as uid `10001`.
- Each architecture builds natively (ARM64 included); nothing is cross-compiled. `CARGO_BUILD_JOBS` defaults to 2 to keep memory low on small hosts; pass `--build-arg CARGO_BUILD_JOBS=8` on a larger machine.
- Only the production binary is built and shipped; the attack lab is not in the image.
- `HEALTHCHECK` runs `zeta-gate healthcheck`, which GETs `http://127.0.0.1:$WEB_PORT/healthz` with a 5 s timeout and exits non-zero on failure. It needs no credentials.
- On SIGTERM the bot stops polling and drains for up to 30 s, so give the container a stop grace period of at least 35 s (`docker-compose.yml` does).

## Dokploy

1. Create a **Compose** service from `cap-compose.yml`. It only needs `CAP_ADMIN_KEY`. capd joins the external `dokploy-network` with the alias `zeta-gate-cap`, and its dashboard is published on the host loopback `127.0.0.1:13000`.
2. Create an **Application** with the Dockerfile build type. Set the variables from `.env.example`, plus `CAP_INTERNAL_URL=http://zeta-gate-cap:3000` and `TRUSTED_PROXY_CIDRS` set to the network of your reverse proxy (for example `10.0.1.0/24`). Mount a volume on `/data`.
3. Attach an HTTPS domain to container port 8080.

To run `cap-compose.yml` on a host without Dokploy, create the network once with `docker network create dokploy-network`.

## Reverse proxy, Cloudflare and client IPs

The bot serves everything on one port (`/v`, `/api/*`, `/cap/*`, `/cap-assets/*`, `/static/*`, `/help`, `/healthz`), so proxy the whole origin to it. The client IP feeds the rate limits and the per-IP farm rule, and is resolved in this order:

1. The socket peer.
2. If the peer is in `TRUSTED_PROXY_CIDRS`, the last `X-Forwarded-For` hop. When the variable is empty, any private peer is trusted, and startup logs a warning if `TRUST_CLOUDFLARE` is on.
3. If that hop is a Cloudflare edge address and `TRUST_CLOUDFLARE=true`, `CF-Connecting-IP`. The Cloudflare ranges are compiled into the binary.

Set `TRUSTED_PROXY_CIDRS` as narrowly as you can: any host inside a trusted network can write its own `X-Forwarded-For`. If you serve through Cloudflare, open `https://gate.example.com/healthz` and check that it reports `"edge":"cloudflare"`, then set `REQUIRE_CLOUDFLARE=true`. From then on, every request that did not come through Cloudflare gets `403`, except `/healthz`.

## Data volume and health

All state lives in one SQLite file, `/data/gate.db` by default (WAL mode). Keep `/data` on a persistent volume: tenure, the spam registry and ban records depend on it. `GET /healthz` always answers `200` with `{"cap":<capd ready>,"edge":"cloudflare","ok":true}` or `"edge":"direct"`. Until the bot has finished its capd setup, the verification API answers `503 cap_down`, and the setup keeps retrying in the background.
