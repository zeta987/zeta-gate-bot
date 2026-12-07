# 概覽

[English](../overview.md) · 正體中文 · [README](../../README.zh-TW.md)

## 功能特色

**入群閘門**

- 超級群組的新成員入群時會立即被禁言。群組內會發出提示訊息並附上按鈕，點選後會開啟與機器人的私訊，由機器人回覆驗證 Mini App。
- 自架 Cap：具備 HashWX 工作量證明、瀏覽器探測、自動化瀏覽器阻擋與行為分析。機器人啟動時會自動設定 capd 與自身的 site key，無需在 Cap 管理面板手動操作。
- 同時支援入群申請：在傳統流程中，機器人會主動私訊申請者；在守衛機器人（guard-bot）流程中，Mini App 會直接在入群申請介面內開啟。
- 通過驗證後，成員預設會進入 24 小時觀察期（僅限傳送文字與圖片），期滿後才獲得完整權限。驗證失敗或逾時的一般移出會附帶冷卻時間，24 小時內重複失敗會逐步加長（1 分鐘、10 分鐘、1 小時、1 天）。成員在驗證期間發出的訊息都會刪除。
- 未開始驗證的逾時，只有在入群提示於 5 秒內送達、驗證服務在整段時限內都正常，且群組不在突襲模式時，才會記一點。若成員在期限前開啟過機器人對話或驗證頁面，逾時仍只適用一般冷卻時間。同一成員在同一群組 7 天內第二次記點會被永久封鎖。通過驗證、管理員在 Telegram 中放行待驗證成員，或成功使用 `/unban`，都會清除該成員在該群組的記點。
- 針對可自訂的風險標記、單一 IP 農場規則、個人資料出現已確認垃圾訊息宣傳目標的帳號，以及真人無法通過驗證而求助的情況，系統會轉交管理員審核，而非直接判定失敗。
- 具備封鎖使用者權限的管理員可透過提示訊息上的按鈕，直接放行或移除任何待驗證成員；從提示訊息移除會永久封鎖該帳號，直到管理員以 `/unban` 解除為止。入群申請被拒後，再次申請仍適用逐步加重的冷卻時間。入群與退群系統訊息會自動刪除（可設定）。

**入群後垃圾訊息分析**

- 服務中的超級群組內每則訊息與編輯都會計分，涵蓋廣告詞庫、宣傳目標（帳號名稱、`t.me` 連結、網址、文字超連結、內嵌按鈕、轉傳來源）、群組的宣傳活動登記表、訊息指紋、新增內容的編輯行為，以及發言者資歷。
- 比對前會先對文字進行正規化（NFKC、移除不可見字元、將西里爾與希臘外觀相似字元對應為拉丁字母、將繁體中文轉為簡體中文），以破解常見的規避手法。
- 提供四種模式，從關閉的 `off`、僅觀察的 `shadow`，到全自動執行的 `enforce`。
- 管理員聊天室會收到審核卡片，提供一鍵確認、放行、刪除或禁言按鈕，自動封鎖通知亦附有撤銷按鈕。
- 以個別群組為單位學習，且僅有管理員能確認。提醒防範廣告的警示與引用廣告的回報，會與廣告本身區別處理。

**社群 `/kick` 與管理員 `/unban`**

- `/kick`：具備封鎖使用者權限的管理員可立即封鎖目標。入群滿 30 天的成員經確認後，可擊落入群未滿 30 天的帳號，並依自身資歷套用冷卻時間（滿 90 天為 1 分鐘、滿 60 天為 30 分鐘、滿 30 天或入群時間未知為 1 小時）。目標會遭永久封鎖，且其過去 48 小時的訊息皆會刪除。
- `/unban`（限具備封鎖使用者權限的管理員）：提供近期封鎖名單選單，或透過 `@username`、ID 或名稱指定對象。該使用者會收到附有重新入群按鈕的私訊。

**選配決策 AI**

- 可選用 OpenAI Decisions 或 Gemini Decisions，對新成員難以判定的訊息提供第二意見，並內建備援供應商、判定快取、斷路器與每日呼叫額度。預設關閉，且絕不會觸發封鎖。

**攻擊實驗室**

- 僅限本機執行的獨立執行檔 `zeta-gate-lab`，能以模擬的 Telegram 環境執行真實閘門，方便你將瀏覽器與自動化工具指向驗證頁面並讀取判定結果。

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

單一行程同時負責長輪詢 Telegram、提供 Mini App 與驗證 API，並將所有狀態儲存在單一 SQLite 檔案中。瀏覽器全程只與機器人通訊：Cap 的小工具檔案、挑戰與兌換皆經由機器人的同源代理轉送，再連同用戶端 IP 一併透過內部網路轉送至 capd。capd 與 Valkey 絕不直接暴露於網際網路。

直接加入群組的流程如下：

1. 成員加入群組。機器人將其禁言、建立驗證工作階段，並在群組傳送提示訊息。通過驗證前發出的任何訊息皆會刪除。
2. 成員點選按鈕。在私訊中，機器人確認該連結屬於本人、執行帳號掃描，並回覆附有 Mini App 按鈕的訊息。
3. 頁面將 Telegram 簽章的 `initData` 送至機器人；機器人驗證後回傳短效頁面權杖。
4. Cap 小工具透過代理完成挑戰求解。機器人請 capd 驗證權杖並讀取風險標記。
5. 機器人據此判定通過、失敗，或將案件送交管理員審核。若 Telegram 拒絕權限變更，系統會將其排入 SQLite 佇列，並在 30 s、2 min、10 min 與 30 min 後重試；若全部失敗，則會請管理員手動解除禁言。

## 開發指南

工具鏈透過 `rust-toolchain.toml` 鎖定為 Rust 1.99.1（edition 2024），並包含 `rustfmt`、`clippy` 與 `llvm-tools-preview`。

```bash
cargo fmt --check
cargo clippy --all-targets --features lab
cargo test --features lab                                     # full suite
cargo test --test spam_gate --test moderation_gate -- --nocapture   # corpus gates with tier tables
cargo llvm-cov --features lab                                 # coverage, needs cargo-llvm-cov
```

測試套件在 `tests/` 之下包含 29 個整合測試檔案及單元測試。其中八個檔案（`bot_handlers`、`gate_account`、`gate_p2`、`lab_smoke`、`moderation_bot`、`moderation_observer`、`tg_poll`、`web_flow`）僅在啟用 `lab` feature 時編譯，因此單純執行 `cargo test` 會略過它們。

| 路徑 | 內容 |
|---|---|
| `src/gate/` | 驗證邏輯：capd 用戶端、`initData` 檢查、判定政策、權限管理、帳號掃描 |
| `src/web/` | axum 伺服器、Mini App、API、Cap 代理、速率限制 |
| `src/bot/` | Telegram 處理器、指令、卡片；所有 zh-TW 文案皆位於 `src/bot/texts.rs` |
| `src/spam/` | 文字正規化、廣告詞庫、宣傳目標、訊息指紋、計分 |
| `src/moderation/` | 處置層級、模式與處置動作 |
| `src/judge/` | 決策 AI 供應商、保護機制、提示詞 |
| `src/tg/` | Bot API 用戶端與更新解析 |
| `src/db/` | SQLite 結構、遷移與查詢 |
| `src/bin/zeta-gate-lab.rs`、`lab/` | 攻擊實驗室與對照實驗套件 |

## 資源使用

此設計的原型版本（glibc、單執行緒 Tokio 執行時期）實測常駐記憶體約為 7 MiB（閒置）與約 20 MiB（負載下 17 至 21 MiB）。正式發行執行檔尚未重新量測。執行時期採用 Tokio 的 `current_thread` 排程器，最多使用 4 條阻塞執行緒；在 glibc Linux 上，每 5 分鐘會呼叫 `malloc_trim` 將已釋放的記憶體歸還系統。映像檔設定了 `MALLOC_ARENA_MAX=2`，在此工作負載下實測表現優於 mimalloc。capd 與 Valkey 以獨立服務執行，未計入這些數字。
