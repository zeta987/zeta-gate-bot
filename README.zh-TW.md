<h1 align="center">zeta-gate</h1>

<p align="center">單一小巧的 Rust 執行檔，提供結合自架 Cap 工作量證明與入群後垃圾訊息分析的 Telegram 入群閘門。</p>

<p align="center"><a href="README.md">English</a> · <b>正體中文</b></p>

zeta-gate 透過兩道防線保護 Telegram 超級群組免受廣告帳號侵擾。新成員入群後會維持禁言，直到在 Telegram Mini App 內通過自架的 [Cap](https://github.com/tiagozip/cap) 檢查。通過後，規則引擎會為每則訊息與編輯計分，從管理員的判定中學習各群組的垃圾訊息宣傳活動，並可執行封鎖、刪文並禁言，或請管理員審核。

> [!NOTE]
> 機器人訊息與頁面皆為正體中文（zh-TW）。選配的決策 AI 提示詞針對討論 AI 工具與 API 的中文社群最佳化。

## 為什麼這樣設計

單靠 CAPTCHA 只能擋下最廉價的機器人。zeta-gate 額外加入：

- **與驗證工作階段綁定的 Cap 流量。** 瀏覽器只能透過機器人的同源代理連線至 capd，且每組挑戰與權杖都專屬於單一驗證工作階段，因此在他處解出的權杖會遭到拒絕。
- **經簽章的身分資訊。** 系統會驗證 Mini App 的 Telegram `initData`，因此偽造或借用的啟動連結無法替他人完成驗證。
- **風險標記。** 當 capd 回報 CDP、隱匿修補、AI 代理或非受信任輸入等標記時，該次驗證會直接失敗。單一 IP 驗證過多帳號時，則會轉交管理員審核。
- **入群後的持續把關。** 像真人一樣操作的有頭瀏覽器，以及收錢入群的真人，仍能通過任何 CAPTCHA。帳號也可能先潛伏，或事後在無害訊息中編輯補上連結。第二道防線會檢查成員入群後發出的內容，包含編輯後的訊息。

| 紅隊測試嘗試方式 | 結果 |
|---|---|
| Playwright、Puppeteer、Selenium；任何無頭模式 | 在 CAPTCHA 階段遭阻擋 |
| 基於 Chromedriver 的隱匿工具 | 因風險標記失敗 |
| 來自擴充功能或 WebView 的指令碼點按；以程式呼叫 `solve()` | 因行為標記失敗 |
| 搭配真實滑鼠輸入的有頭且修補過 CDP 的驅動程式；作業系統層級的輸入自動化 | **仍可通過** |

## 功能特色

- **入群閘門**：入群時立即禁言、Mini App 驗證、支援入群申請，以及預設 24 小時觀察期。驗證失敗或逾時通常會給予逐步加重的暫時封鎖；同一群組 7 天內第二次符合條件的未開始驗證逾時會永久封鎖。管理員也可以從群內的驗證提示永久移除成員。這兩種永久封鎖都可以用 `/unban` 解除。
- **垃圾訊息分析**：廣告詞庫、宣傳帳號名稱與連結、各群組獨立的宣傳活動登記表、訊息指紋、編輯追蹤與發言者資歷。比對前會先正規化文字，以破解外觀相似字元與不可見字元的規避手法。
- **內容審核模式**：支援 `off`、`shadow`（影子模式）、`confirmed`（預設）與 `enforce`，並在私密管理員聊天室提供審核卡片與一鍵撤銷功能。
- **社群工具**包含供管理員與資深群友使用的 `/kick`、附選單的 `/unban`，以及供管理員執行成員巡查的 `/sweep`。[審核群群主](docs/zh-TW/moderation.md#從審核群永久封鎖成員)可用 `/kick 42`，在所有群組都查證完畢且只有一個來源群符合條件時，永久封鎖該成員。
- **選配 AI**：針對新成員難以判定的訊息提供輔助的決策 AI（OpenAI 或 Gemini Decisions），以及從已確認廣告中提出新規則建議的廣告模式學習。兩者皆預設關閉，且皆不會自行封鎖任何人。
- **攻擊實驗室**：`zeta-gate-lab` 可搭配模擬的 Telegram 環境執行真實閘門，供本機進行安全性測試。
- **輕量資源占用**：原型實測閒置時常駐記憶體約 7 MiB，負載下約 20 MiB。

## 運作方式

```mermaid
flowchart LR
    TG["Telegram Bot API"]
    BOT["zeta-gate: poller, web server, SQLite"]
    BR["Member browser: Telegram Mini App"]
    CAP["capd: Cap server"]
    VK[("Valkey")]
    BOT -->|"long polling over HTTPS"| TG
    BR -->|"HTTPS via reverse proxy or Cloudflare"| BOT
    BOT -->|"private network"| CAP
    CAP --> VK
```

單一行程同時負責長輪詢 Telegram、提供 Mini App 與其 API，並將所有狀態保存在單一 SQLite 檔案中。瀏覽器只與機器人通訊。Cap 的小工具檔案、挑戰與兌換皆經由機器人的代理轉送至 capd，而 capd 與 Valkey 則留在內部網路中。

1. 成員加入群組。機器人將其禁言，並在群組中傳送驗證提示訊息。
2. 成員在與機器人的私訊中開啟 Mini App。
3. 機器人檢查經簽章的 `initData`，接著交由 capd 驗證已解出的 Cap 權杖並回報風險標記。
4. 機器人據此判定通過、失敗，或將案件送交管理員審核。

## 快速開始

你需要 Docker Compose 2.24 以上版本、一個指向機器人的公開 HTTPS 來源（反向代理或通道），以及從 BotFather 取得的機器人權杖。

```bash
git clone https://github.com/zeta987/zeta-gate-bot.git
cd zeta-gate-bot
cp .env.example .env
# Fill in BOT_TOKEN, PUBLIC_BASE_URL, CAP_ADMIN_KEY (e.g. openssl rand -hex 24) and ALLOWED_CHAT_IDS
docker compose up -d --build
curl http://127.0.0.1:8080/healthz
# {"cap":true,"edge":"direct","ok":true}
```

這會啟動機器人、capd 與 Valkey。機器人監聽於 `127.0.0.1:8080`，請將對應 `PUBLIC_BASE_URL` 的反向代理或通道指向該位址。接著：

1. 將機器人加入**超級群組**並設為管理員，授予封鎖使用者、刪除訊息與新增成員的權限。
2. 將 `ALLOWED_CHAT_IDS` 設為你的群組 ID。若留空，機器人會服務它所加入的所有群組。
3. 將 `ADMIN_CHAT_ID` 設為私密的管理員群組以接收審核卡片。預設的 `MODERATION_MODE=confirmed` 只會套用[封鎖層級](docs/zh-TW/moderation.md#處置層級)；若想先不執行自動處置，可使用 `shadow`（影子模式）。

執行檔僅從行程環境變數讀取設定，本身不會載入 `.env`。所有設定項目皆列於 [`.env.example`](.env.example)。

## 文件

| 主題 | 正體中文 | English |
|---|---|---|
| 概覽：完整功能清單、驗證流程、原始碼結構 | [概覽](docs/zh-TW/overview.md) | [overview](docs/overview.md) |
| 部署方式：Docker、Dokploy、反向代理、用戶端 IP | [部署方式](docs/zh-TW/deployment.md) | [deployment](docs/deployment.md) |
| 設定說明：所有環境變數 | [設定說明](docs/zh-TW/configuration.md) | [configuration](docs/configuration.md) |
| 內容審核：計分方式、處置層級、審核卡片、學習機制 | [內容審核](docs/zh-TW/moderation.md) | [moderation](docs/moderation.md) |
| 決策 AI | [決策 AI](docs/zh-TW/decision-ai.md) | [decision-ai](docs/decision-ai.md) |
| 廣告模式學習與成員巡查 | [廣告模式學習](docs/zh-TW/pattern-learner.md) | [pattern-learner](docs/pattern-learner.md) |
| 攻擊實驗室 | [安全性測試](docs/zh-TW/security-lab.md) | [security-lab](docs/security-lab.md) |
| 儲存資料與保留期限 | [資料與隱私](docs/zh-TW/privacy.md) | [privacy](docs/privacy.md) |

## 開發

工具鏈在 `rust-toolchain.toml` 中鎖定為 Rust 1.99.1（edition 2024）。

```bash
cargo fmt --check
cargo clippy --all-targets --features lab
cargo test --features lab                                           # full suite
cargo test --test spam_gate --test moderation_gate -- --nocapture   # spam corpus gates
```

有數項整合測試僅在啟用 `lab` feature 時編譯，因此直接執行 `cargo test` 會略過它們。

## 授權與致謝

zeta-gate 採用 [MIT License](LICENSE) 釋出。

- tiagozip 的 [Cap](https://github.com/tiagozip/cap)（Apache-2.0）提供工作量證明與瀏覽器檢查。它以獨立服務執行，並未內嵌打包。
- `data/TSCharacters.txt` 取自 [OpenCC](https://github.com/BYVoid/OpenCC)（Apache-2.0）；詳見 `data/OPENCC-NOTICE`。
- `src/spam/public_suffix_list.dat` 為 [Public Suffix List](https://publicsuffix.org)（MPL-2.0）。
- 社群 `/kick` 規則的靈感來自 [z-mio/judgment-bot](https://github.com/z-mio/judgment-bot)（MIT）。
