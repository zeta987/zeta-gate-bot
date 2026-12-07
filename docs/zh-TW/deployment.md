# 部署方式

[English](../deployment.md) · 正體中文 · [README](../../README.zh-TW.md)

zeta-gate 以兩個服務運作：

| 服務 | 內容 |
|---|---|
| 機器人 | 由 `Dockerfile` 建置的 `zeta-gate` 映像檔，掛載 `/data` 磁碟區並在連接埠 8080 前方提供 HTTPS |
| Cap | 採用預建映像檔的 capd（`tiago2/cap:4.0.23`）與 Valkey（`valkey/valkey:9-alpine`），僅能由機器人透過內部網路存取 |

## 任意 Docker 主機

`docker-compose.yml`（見「快速開始」）會在同一台主機上同時執行兩項服務。若要自行建置並執行映像檔：

```bash
docker build -t zeta-gate .
docker run -d --env-file .env -v zeta-gate-data:/data -p 127.0.0.1:8080:8080 zeta-gate
```

容器必須能透過 `CAP_INTERNAL_URL` 連線至 capd，因此請將其置於與 capd 相同的 Docker 網路中。

關於此映像檔：

- 以 cargo-chef 在 `rust:1.99.1-slim-trixie` 上建置；執行期映像檔為 `gcr.io/distroless/cc-debian13:nonroot`（不含 shell 與套件管理器），以 uid `10001` 執行。
- 各架構皆原生建置（包含 ARM64），不進行交叉編譯。`CARGO_BUILD_JOBS` 預設為 2，以在小型主機上降低記憶體用量；若主機規格較高，可傳入 `--build-arg CARGO_BUILD_JOBS=8`。
- 映像檔僅建置並打包正式環境執行檔，不包含攻擊實驗室。
- `HEALTHCHECK` 會執行 `zeta-gate healthcheck`，以 5 s 逾時對 `http://127.0.0.1:$WEB_PORT/healthz` 傳送 GET 請求，失敗時回傳非零結束碼，且不需任何憑證。
- 收到 SIGTERM 時，機器人會停止輪詢並進行最長 30 s 的優雅收尾，因此請給予容器至少 35 s 的停止寬限期（`docker-compose.yml` 已如此設定）。

## Dokploy

1. 以 `cap-compose.yml` 建立 **Compose** 服務，只需設定 `CAP_ADMIN_KEY`。capd 會加入外部的 `dokploy-network` 並使用別名 `zeta-gate-cap`，其管理面板則發布於主機回送位址 `127.0.0.1:13000`。
2. 建立建置類型為 Dockerfile 的 **Application**，填入 `.env.example` 中的環境變數，外加 `CAP_INTERNAL_URL=http://zeta-gate-cap:3000`，並將 `TRUSTED_PROXY_CIDRS` 設為反向代理所在的網段（例如 `10.0.1.0/24`），同時掛載 `/data` 磁碟區。
3. 將 HTTPS 網域綁定至容器連接埠 8080。

若要在沒有 Dokploy 的主機上執行 `cap-compose.yml`，請先執行一次 `docker network create dokploy-network` 建立網路。

## 反向代理、Cloudflare 與用戶端 IP

機器人在單一連接埠提供所有路由（`/v`、`/api/*`、`/cap/*`、`/cap-assets/*`、`/static/*`、`/help`、`/healthz`），因此直接將整個來源反向代理至機器人即可。用戶端 IP 會用於速率限制與單一 IP 農場規則，解析順序如下：

1. Socket 對端位址。
2. 若對端位址位於 `TRUSTED_PROXY_CIDRS` 中，則取 `X-Forwarded-For` 的最後一跳。若此變數為空，系統會信任任何私有網段對端，且若同時開啟 `TRUST_CLOUDFLARE`，啟動時會記錄警告。
3. 若該跳為 Cloudflare 邊緣節點位址且 `TRUST_CLOUDFLARE=true`，則取 `CF-Connecting-IP`。Cloudflare IP 網段已直接編譯進執行檔中。

請盡可能縮窄 `TRUSTED_PROXY_CIDRS` 的範圍：受信任網段內的任何主機都能自行偽造 `X-Forwarded-For`。若你透過 Cloudflare 提供服務，請開啟 `https://gate.example.com/healthz` 確認回傳 `"edge":"cloudflare"`，再設定 `REQUIRE_CLOUDFLARE=true`。此後除 `/healthz` 外，所有未經 Cloudflare 的請求都會收到 `403`。

## 資料磁碟區與健康狀態

所有狀態皆存於單一 SQLite 檔案，預設為 `/data/gate.db`（WAL 模式）。請務必將 `/data` 掛載於持續性磁碟區，因為成員資歷、垃圾訊息登記表與封鎖紀錄都仰賴此檔案。`GET /healthz` 永遠回傳 `200` 與 `{"cap":<capd ready>,"edge":"cloudflare","ok":true}` 或 `"edge":"direct"`。在機器人完成 capd 初始化設定前，驗證 API 會回應 `503 cap_down`，系統同時會在背景持續重試。
