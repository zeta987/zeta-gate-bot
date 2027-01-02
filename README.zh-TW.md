<h1 align="center">zeta-gate</h1>

<p align="center">單一小巧的 Rust 執行檔，提供結合自架 Cap 工作量證明與入群後垃圾訊息分析的 Telegram 入群閘門。</p>

<p align="center"><a href="README.md">English</a> · <b>正體中文</b></p>

zeta-gate 用來保護 Telegram 超級群組，從成員入群到後續發言都持續把關。新成員通常會先被禁言，直到在 Telegram Mini App 通過自架的 [Cap](https://github.com/tiagozip/cap) 驗證。之後機器人會檢查每則訊息與編輯內容，依狀況交給管理員審核、刪文並禁言，或直接封鎖帳號。

> [!NOTE]
> 群組公告與驗證頁支援正體中文、簡體中文、英文、日文及俄文，管理介面維持正體中文。選配的決策 AI 提示詞針對討論 AI 工具與 API 的中文社群最佳化。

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
- **從管理員判定學習。** 模式學習可以提出訊息審核規則，已啟用的入群規則在 `confirmed` 或 `enforce` 模式下可以自動封鎖符合條件的直接入群者。各群也能從近 30 天內、成員在驗證階段經管理員透過機器人拒絕並移除的紀錄裡辨識[姓名規律](docs/zh-TW/pattern-learner.md#自學姓名模式)，條件達標時可永久封鎖符合的直接入群帳號。只要有合格對照或管理員放行過的帳號符合，就不會採用該規律。在審核群輸入 `/learned feedback` 即可查看統計。
- **選配決策 AI。** zeta-gate 採用類似 [Jev](https://typesafe.ai/blog/introducing-system-one-models-and-jev) 的決策方式判讀可疑訊息，支援 [OpenAI Decisions API](https://developers.openai.com/api/docs/guides/decisions) 與 [Gemini Decision 2](https://aistudio.google.com/docs/models/gemini-decision-2)。模型會對「有沒有在推銷？」「有沒有引導讀者私下聯絡？」這類問題直接回傳機率與意圖分類，不必生成文字回覆。另行啟用時，Gemini 也能判讀媒體附件。單憑模型分數無法封鎖成員，本機姓名比對也不需要 AI 金鑰。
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

1. 成員直接入群時，機器人通常會先禁言並送出驗證提示。如果[已啟用的入群規則](docs/zh-TW/moderation.md#學習的入群規則)或達標的姓名規律觸發封鎖，機器人就會封鎖該帳號並通知管理員，封鎖也可能發生在驗證提示送出之前。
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
2. 將所有來源群組 ID 列入 `ALLOWED_CHAT_IDS`。若留空，機器人會服務它所加入的所有群組。
3. 將 `ADMIN_CHAT_ID` 設為私密的管理員群組以接收審核卡片，並將審核群 ID 一併列入 `ALLOWED_CHAT_IDS`。預設的 `MODERATION_MODE=confirmed` 只會套用[封鎖層級](docs/zh-TW/moderation.md#處置層級)；若想先不執行自動處置，可使用 `shadow`（影子模式）。

執行檔僅從行程環境變數讀取設定，本身不會載入 `.env`。所有設定項目皆列於 [`.env.example`](.env.example)。

> [!IMPORTANT]
> 學習功能預設關閉，啟用前請先確認[學習器設定](docs/zh-TW/configuration.md#廣告模式學習)。使用 `JOIN_RULES=auto` 時，先前的拒絕紀錄可能已足以觸發永久封鎖。若不希望這些學到的入群規則執行封鎖，請改設 `JOIN_RULES=shadow`，其他功能仍照原設定運作。

## 指令

請將私密審核群設為 `ADMIN_CHAT_ID`。若 `ALLOWED_CHAT_IDS` 非空，請列入審核群與獲授權的來源群。機器人收到自身成員狀態更新時會退出清單外的群組。列入清單的審核群也會套用一般入群驗證與內容審核，但不得加入共用池。

`/kick` 封鎖成功後，機器人會嘗試刪除該帳號在來源群過去 48 小時內最多 200 則已索引訊息。若用指令回覆對方的訊息，也會嘗試刪除該則原訊息。巡查卡的「移出」按鈕只會讓成員離群 60 秒。

Telegram 的斜線指令選單會依聊天室、身分與啟用的功能調整。下列指令仍可用空格分隔後手動輸入，方括號表示可省略的參數。選單捷徑沿用原指令的權限與參數。

- 群組管理員可選用 `/raid_status`、`/raid_on`、`/raid_off`。在審核群切換模式時須加上來源群 ID，例如 `/raid_on -100111`。
- 設定共用教學後，審核群選單會列出 `/teachall_list`、`/teachall_remove`、`/teachall_help`、`/teachstatus_list`、`/teachstatus_remove` 和 `/teachstatus_emoji`，限現任審核群群主使用。

### 私密審核群

下表的「群主」指現任審核群群主。[跨群封鎖](docs/zh-TW/moderation.md#從審核群永久封鎖成員)請用本人帳號傳送新訊息，群主和機器人都須在來源群具備封鎖權限。

| 用途 | 指令 | 誰能用 | 效果與限制 |
|---|---|---|---|
| 依使用者 ID 封鎖 | `/kick 42` | 群主 | 查證完整且只有一群符合時，**立即永久封鎖**。已確認無權限的群組會跳過。多群符合或查證不全時不封鎖。 |
| 指定來源群 | `/kick -100111 42` | 群主 | 只在指定群組永久封鎖。群組 ID 須保留負號。 |
| 回覆單人廣告原卡 | `/kick` | 群主 | 永久封鎖仍待審或已自動禁言的案件當事人。 |
| 回覆巡查或提名原卡 | `/kick 1 2` 或 `/kick A1 A3` | 發起該批次的群主 | 只永久封鎖指令列出的編號，不受勾選狀態影響。 |
| 跨群解封 | `/unban -100111 42` | 群主 | 即使群主不是來源群管理員，也能在機器人有封鎖權限的受管群組解封指定帳號。 |
| [成員巡查](docs/zh-TW/pattern-learner.md#成員巡查) | `/sweep` 或 `/sweep <群組>` | 有封鎖權的來源群管理員 | 按鈕選群或用群名篩選。填 ID、公開群帳號或支援的連結會自動巡完已觀察名單，不自動處置。 |
| 查巡查結果 | `/sweepstatus <編號>` | 仍有權限的發起人 | 顯示已記錄的結果。原卡的「移出」為 60 秒，「封鎖」為永久封鎖。 |
| 查突襲狀態 | `/raid status` | 具名審核群管理員 | 列出受管群組中進行中的突襲。 |
| 切換突襲模式 | `/raid on -100111`、`/raid off -100111` | 具名審核群管理員 | 須指定允許的超級群組，且機器人須為該群管理員。手動開啟後須手動關閉。 |
| **教學與加入黑名單** | 用 `/teachall` 回覆素材，或傳送 `/teachall <文案或網址>` | 群主 | 自動辨識素材，同時寫入教學清單與本機黑名單。 |
| 管理合併清單 | `/teachall list [頁碼] [關鍵字]`、`/teachall remove <合併編號>` | 群主 | 搜尋不新增、不送評。點「私訊查看」可讀原文，整份撤回會一併刪除原文。 |
| 指定表情狀態 | `/teachstatus 42`、`/teachstatus emoji <表情ID>` | 群主 | 指定使用者目前的狀態或單顆表情。用 `/teachstatus list [頁碼]` 查詢、`/teachstatus remove <編號>` 撤回。 |
| 產生學習摘要 | `/digest` | 審核群管理員 | 啟用模式學習後，可執行一次學習並查看提案。 |
| 管理規則 | `/learned` | 審核群管理員 | 檢視及管理已學習的規則。選用的[頭貼風格統計](docs/zh-TW/pattern-learner.md#頭貼風格)只列出你同時管理的來源群。 |
| [本機自學回饋](docs/zh-TW/pattern-learner.md#本機自學回饋) | `/learned feedback [頁碼]` | 同時管理審核群與來源群的管理員 | 查看近 30 天的權重、[姓名模式統計](docs/zh-TW/pattern-learner.md#自學姓名模式)、送審規則及 Gemini 樣本數。每頁一群，預設第 1 頁。 |
| 查看說明 | `/help` | 群內成員 | 依目前設定顯示管理指南。 |

`/teachall list`、素材關鍵字搜尋、`/teachstatus list` 和 `/learned` 都會自動列出全部結果，內容較多時會分成多則訊息傳送。兩種教學清單都可以指定頁碼，只看該頁。

巡查找到候選人時，機器人還會嘗試傳送可搜尋的唯讀檔案 `sweep.html`。請在本機用瀏覽器開啟，回到 Telegram 原卡進行處置。**請勿轉傳檔案。**

例如用 `/teachall list example.org` 搜尋。手動或自動收錄成功的樣本會在本機保存可能含敏感資料的文字、網址、簡介或媒體說明，不保存附件本體。指令清除後，仍只有現任審核群群主能在本人私訊查看原文。舊資料若只有指紋，可能須輸入完整文案、網址或帳號。

`/teachall https://example.org/offer` 會單獨列入該網址，單貼 @帳號或邀請連結也一樣。貼整段廣告則比對文案，不會將其中的連結單獨加黑。自 v0.1.1 起，用 `/teachall` 手動新增或重提的純文字若有明確商業招攬特徵且無聯絡方式，入群簡介全文精確相符時**只送審**。

[共用教學](docs/zh-TW/moderation.md#手動樣本)須在 `SHARED_CONFIRMATION_GROUPS` 明列唯一一個共用池，包含至少兩個允許的來源群，排除審核群。沒有決策 API 也能在本機比對黑名單。啟用 Gemini 評分時，機器人會將選取的教學素材傳給 Google。

不使用決策 API 的設定範例，第一個 ID 是審核群，後兩個是來源群。

```dotenv
ADMIN_CHAT_ID=-1001234567890
ALLOWED_CHAT_IDS=-1001234567890,-1001234567891,-1002345678901
SHARED_CONFIRMATION_GROUPS=-1001234567891,-1002345678901
LLM_MODE=off
```

### 機器人管理的來源群

| 用途 | 指令 | 誰能用 | 效果與限制 |
|---|---|---|---|
| 封鎖成員 | 用 `/kick` 回覆對方訊息，或輸入 `/kick 42`、`/kick @example_seller`、`/kick t.me/example_seller` | 有封鎖權的管理員 | 核對後永久封鎖。可回覆機器人入群前成員本人發出的舊訊息。已知帳號會重查目前的使用者名稱。 |
| [私訊選人](docs/zh-TW/moderation.md#在來源群用-kick-指定成員) | `/kick @example_seller` | 有封鎖權的具名管理員 | 遇到陌生帳號時，5 分鐘內到私訊選人。機器人會核對群籍與帳號，確認群組及對象後才永久封鎖。 |
| 封鎖發文頻道 | 用 `/kick` 回覆頻道貼文，或輸入 `/kick <頻道負數ID>` | 有封鎖權的管理員 | 禁止該頻道在本群發文。 |
| 群友協助處置 | 用 `/kick` 回覆對方訊息，或輸入 `/kick 42` | 資深群友 | 確認後永久封鎖，有冷卻時間。預設發起人須入群滿 30 天、對象未滿 30 天，兩項門檻皆可調整。 |
| 解封成員 | `/unban` 或 `/unban <ID、@帳號或姓名>` | 本群有封鎖權的管理員或審核群群主本人 | 不帶參數會開啟近期封鎖名單。姓名或帳號只符合一人時可直接解封。機器人須有封鎖權。 |
| 解封頻道 | `/unban <頻道負數ID>` | 限本群有封鎖權的管理員 | 允許該頻道重新發文。 |
| 查詢或切換突襲模式 | `/raid status`、`/raid on`、`/raid off` | 有封鎖權的具名管理員 | 只影響本超級群組。手動開啟後須手動關閉。 |
| 查看說明 | `/help` | 群內成員 | 以群組語言顯示操作說明。 |

`/start` 僅供私訊機器人時使用，可查看說明或透過連結開啟驗證、選人流程。

## 文件

[更新紀錄](CHANGELOG.zh-TW.md) · [English changelog](CHANGELOG.md)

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
