# 安全性測試

[English](../security-lab.md) · 正體中文 · [README](../../README.zh-TW.md)

`zeta-gate-lab` 會搭配記憶體內的模擬 Telegram 用戶端執行真實閘門（路由器、驗證器、SQLite 結構與 capd 用戶端）。它模擬已持有簽章 Mini App 啟動網址的攻擊者（如同 MTProto userbot 所能取得的連結），讓你可直接將任何瀏覽器或自動化工具指向驗證頁面並讀回判定結果。

**僅限本機**。實驗室僅會繫結於 `127.0.0.1`。只要以任何形式設定了 `BOT_TOKEN` 就會拒絕啟動，絕不載入 `.env`，每次執行都以全新隨機權杖簽署 `initData`，且不呼叫任何 Bot API（頁面仍會從 telegram.org 載入 `telegram-web-app.js`）。請僅針對自己的部署與專供實驗室使用的 capd 執行：它會建立或更新專屬的 site key（`attack-lab-prod`、`attack-lab-open` 或 `--key-name`）。其資料庫存放於執行時建立的暫存目錄中，程式結束後會保留，路徑會寫入記錄中。

```bash
docker network create dokploy-network            # once, on a host without Dokploy
export CAP_ADMIN_KEY="$(openssl rand -hex 24)"
docker compose -p zeta-gate-lab -f cap-compose.yml up -d
export CAP_INTERNAL_URL=http://127.0.0.1:13000
cargo run --features lab --bin zeta-gate-lab -- --port 8090 --open
```

實驗室就緒時會在標準輸出（stdout）印出 `LAB_READY port=<port>`，若無法連線至 capd 則會在約 15 s 內結束。除 `VERIFY_TIMEOUT=900` 與 `TRUST_CLOUDFLARE=false` 外，其餘皆沿用正式環境預設值。

| 選項 | 效果 |
|---|---|
| `--port <port>` | `127.0.0.1` 上的連接埠，預設為 8090；設為 `0` 會自動挑選可用連接埠。 |
| `--open` | 關閉閘門的單一 IP 與單一工作階段限制以及農場規則（仍保留全路由上限），並將 capd 實驗室金鑰的單一 IP 上限提高至每 5 s 10,000 次請求，讓結果完全取決於 capd 自身的檢查。 |
| `--legacy-markers` | 僅依最初的六個字首（`cdp_`、`stealth_descriptors`、`attach_shadow_patched`、`document_intercepted`、`html_automation_attr`、`agent:`）判定失敗，不計入行為標記。 |
| `--key-name <name>` | capd site key 名稱。 |

除了閘門原有路由外，另提供以下端點：

- `POST /lab/session` 可帶選填主體 `{"platform": "tdesktop", "user_id": 123456}`（預設平台為 `android`，隨機使用者），回傳 `{"sid", "url", "initData", "user_id"}`。請在受測瀏覽器中開啟 `url`；它如同 Telegram 用戶端啟動一般帶有 `#tgWebAppData=…`。`initData` 有效時間為 10 分鐘，工作階段則為 15 分鐘。
- `GET /lab/result?sid=<sid>` 回傳 `{"status", "reason", "flags", "attempts", "challenges"}`。

**對照實驗**：`lab/extension-clicker/` 是一個未封裝的 Manifest V3 擴充功能，其隔離世界內容指令碼會直接點按 Cap 小工具：無 CDP、無自動化旗標，也沒有注入頁面指令碼。`lab/examples/run_ext.py`（Python 3.10+，僅使用標準函式庫）會每次建立全新瀏覽器設定檔重複進行試驗，並針對每次試驗輸出一行 JSON。請分別加上與不加 `--legacy-markers` 各執行一次：僅使用最初六個字首時，點按器預期能通過，同時 capd 會回報 `bh_untrusted_activation` 與 `behavior:automated`；使用內建清單時，同一試驗則應以原因 `risk:bh_untrusted_activation,behavior:automated` 失敗。這些皆為預期現象而非保證，請針對你自己的 capd 版本與設定執行試驗並比對 `flags`。詳見 [`lab/README.md`](../../lab/README.md)。
