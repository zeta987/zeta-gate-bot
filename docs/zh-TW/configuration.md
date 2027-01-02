# 設定說明

[English](../configuration.md) · 正體中文 · [README](../../README.zh-TW.md)

設定皆透過環境變數傳入。解析規則如下：

- 必填變數不可為空。
- **嚴格布林值**（`RISK_FAIL_DEFAULTS`、`CAP_DETECT_AUTOMATED_INTERACTIONS`、`ACCOUNT_SCAN`、`PROBATION_ALLOW_PHOTOS`）僅接受不分大小寫的 `1`/`true`/`yes`/`on` 或 `0`/`false`/`no`/`off`。任何其他值（包含空值）都會導致啟動中止。
- 其他布林值會將 `1`/`true`/`yes`/`on` 視為 true，其餘文字視為 false；空值則採用預設值。
- 整數型別留空時採用預設值。
- 帶有預設值的文字設定（`CAP_INTERNAL_URL`、`CAP_SITE_KEY_NAME`、`CAP_BLOCK_AGENTS`、`CAP_BEHAVIOR`、`DB_PATH`、`WEB_HOST`、`LOG_LEVEL`）若設為空值會保留為空；僅在未設定該變數時才會套用預設值。若要使用預設值，請直接刪除該行，而非寫成 `KEY=`。
- 模式值必須為精確的小寫標籤；`LOG_LEVEL` 則為大寫。

## 必填設定

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `BOT_TOKEN` | | 從 BotFather 取得的 Bot API 權杖。 |
| `PUBLIC_BASE_URL` | | 機器人的公開 HTTPS 來源，例如 `https://gate.example.com`。用於 Mini App 網址與 capd 的 CORS 來源。結尾的 `/` 會自動移除。 |
| `CAP_ADMIN_KEY` | | capd 的管理金鑰（亦為管理面板密碼）。機器人用以管理自身的 site key。請使用夠長的隨機值。 |

## 群組與驗證

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `ALLOWED_CHAT_IDS` | 空 | 以逗號分隔的服務聊天室 ID，例如 `-1001234567890`。留空表示服務機器人加入的所有群組。若清單非空而機器人被加入未列其中的群組，會傳送通知並自動退出。 |
| `VERIFY_TIMEOUT` | `300` | 新成員完成驗證的時限（秒）。 |
| `REVIEW_TIMEOUT` | `1800` | 直接入群遭系統自動送審時，管理員可處理的時限（秒）。由成員自行請求的審核則維持原有時限。 |
| `INITDATA_MAX_AGE` | `600` | Mini App `initData` 簽章的最大有效時間（秒）。 |
| `PROBATION_SECONDS` | `86400` | 通過驗證後，成員僅能傳送文字（以及圖片，見下方）的觀察期秒數。設為 `0` 立即給予完整權限；否則須介於 30 至 31622400（366 天）之間，因為 Telegram 會將超出此範圍的限制視為永久限制。 |
| `PROBATION_ALLOW_PHOTOS` | `true` | 嚴格布林值。是否允許在觀察期間傳送圖片。 |
| `DELETE_SERVICE_MESSAGES` | `true` | 是否刪除入群與退群系統訊息。 |
| `ACCOUNT_SCAN` | `true` | 嚴格布林值。直接入群的驗證開始時，檢查入群者的個人簡介、個人頻道標題與使用者名稱，以及最多 5 則個人頻道貼文，比對是否包含本群已確認為垃圾訊息的宣傳目標。命中時，即使通過驗證也會送交審核，並對該成員日後的訊息加計 2 分。 |
| `GATE_BIO_DENYLIST` | 空白 | 明列的受管群共用一份黑名單，管理群除外。對不含換行的 UTF-8 字串 `gate-bio-v1:<destination>` 計算 SHA-256，多筆以逗號分隔。目的地使用不含 `@` 的小寫 Telegram 帳號，或保留大小寫的 `t.me/+InviteCode`。實際設定請留在私人環境中。 |
| `ATTEST_MODE` | `log` | `off` 或 `log`。`log` 會將 Mini App 的用戶端環境回報存入工作階段，並附加於判定記錄中，絕不會改變判定結果。 |

須啟用 `ACCOUNT_SCAN`、明列 `ALLOWED_CHAT_IDS`、設定獨立管理群，且來源群使用 `confirmed` 或 `enforce`。即使未開啟 AI 也能比對。成員自行直接入群時，機器人先禁言，再比對簡介，最後才發驗證按鈕。若 Telegram 先送達入群服務訊息，機器人會等成員更新確認本人直接加入，命中時撤下已發出的按鈕。符合條件的新成員若精確命中，機器人會永久封鎖並清除訊息。解封無法還原訊息。已核准或曾通過本群直接入群驗證的成員豁免。讀不到簡介時照常驗證。

例如，若要預先封鎖簡介中的虛構目的地 `@example_seller`，請在本機對 `gate-bio-v1:example_seller` 計算 SHA-256，將 64 位十六進位摘要以逗號追加至私人設定 `GATE_BIO_DENYLIST`，保留原有項目並重啟機器人。無須先發送廣告。Gemini 的單次判定不會改寫這份清單。要讓機器人從實際訊息學習，請在[審核卡](moderation.md#管理員卡片)上確認廣告。

## 突襲模式

突襲設定使用正整數，通過百分比也可設為 0。各群組分別計算時間窗內需驗證的直接加入帳號數，同一帳號只計一次。五分鐘觸發條件另有驗證結果數量及通過比例門檻。驗證提示收到 Telegram 429 時，則須達到 60 秒內的加入人數門檻。

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `RAID_JOINS_PER_MINUTE` | `10` | 最近 60 秒內，需驗證的直接加入帳號數達到此值時，進入突襲模式。同一帳號只計一次。 |
| `RAID_JOINS_PER_5_MINUTES` | `15` | 五分鐘觸發條件要求最近 300 秒內，需驗證的直接加入帳號數達到此值。同一帳號只計一次。 |
| `RAID_MIN_RESOLVED_OUTCOMES` | `10` | 五分鐘觸發條件要求最近 `300 + VERIFY_TIMEOUT` 秒內，已有結果的直接入群驗證至少達到此數量。 |
| `RAID_MAX_PASS_PERCENT` | `20` | 五分鐘觸發條件允許的最高通過百分比，以已有結果的驗證為分母。接受 0 至 100 的整數。 |
| `RAID_RATE_LIMIT_MIN_JOINS_PER_MINUTE` | `5` | 驗證提示收到 Telegram 429 時，最近 60 秒內需驗證的不同直接加入帳號至少達到此數量，才會進入突襲模式。 |
| `RAID_MIN_SECONDS` | `600` | 自動進入的突襲模式至少要持續的秒數。 |
| `RAID_END_BELOW_JOINS_PER_5_MINUTES` | `5` | 自動進入的突襲模式在達到最短持續時間後，若最近五分鐘的加入人數嚴格低於此值，就會結束。 |

驗證行為與管理員操作請見[突襲模式](overview.md#突襲模式)。

## Cap

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `CAP_INTERNAL_URL` | `http://cap:3000` | 內部網路上的 capd 基底網址（HTTP 或 HTTPS，不可含查詢字串或片段）。 |
| `CAP_SITE_KEY_NAME` | `zeta-gate` | 機器人建立或沿用的 capd site key 名稱。 |
| `CAP_HASHWX_DIFFICULTY` | `1000000` | 套用於 site key 的 HashWX 難度。 |
| `CAP_BLOCK_AGENTS` | `identified` | capd 的 `blockAgents` 設定值。 |
| `CAP_BEHAVIOR` | `report` | capd 的 `behavior` 設定值。`report` 僅分析並回報而不在 capd 端阻擋，由機器人依回報的標記決定處置。 |
| `CAP_DETECT_AUTOMATED_INTERACTIONS` | `true` | 嚴格布林值。capd 的 `detectAutomatedInteractions` 設定值。 |

機器人啟動時會登入 capd，設定用戶端 IP 標頭與自架小工具檔案（widget 0.1.65、WASM 0.0.8，於 capd 4.0.23 測試通過），將 capd 分析資料保留 30 天並在 7 天後匿名化，同時套用上述 site key 設定，並啟用瀏覽器探測、自動化瀏覽器阻擋與 `PUBLIC_BASE_URL` 的 CORS 來源。若儲存的 site secret 是以不同的管理金鑰加密封存，機器人會輪替金鑰並記錄警告。

## 判定規則與限制

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `MAX_CAP_ATTEMPTS` | `3` | 單一工作階段在判定失敗前允許的 Cap 驗證失敗次數；在此之前會請成員重試。 |
| `MAX_CHALLENGES_PER_SESSION` | `12` | 單一工作階段最多可請求的 Cap 挑戰次數。 |
| `MAX_REDEEMS_PER_SESSION` | `6` | 單一工作階段最多可提交的 Cap 兌換次數。 |
| `IP_MAX_USERS_PER_HOUR` | `4` | 單一 IP（IPv4 位址或 IPv6 /64）一小時內可通過驗證的不同帳號數上限；超過的下一個帳號會送交審核。設為 `0` 以下停用此規則。 |
| `RISK_FAIL_DEFAULTS` | `true` | 嚴格布林值。是否納入內建的失敗字首清單。設為 `false` 時僅套用 `RISK_FAIL_PREFIXES`。 |
| `RISK_FAIL_PREFIXES` | 空 | 以逗號分隔的額外失敗標記字首。只會擴充內建清單，無法移除內建條目。 |
| `RISK_REVIEW_PREFIXES` | 空 | 以逗號分隔的送審標記字首，命中時將工作階段送交管理員審核。系統會先檢查失敗字首。 |
| `REVIEW_CARDS_PER_CHAT_PER_10MIN` | `5` | 每個群組每 10 分鐘針對直接入群發出的新審核提示上限。超過時頁面會回應 `429 review_busy`。 |
| `RATE_LIMIT_MAX_KEYS` | `200000` | 依 IP 與依工作階段速率限制對應表的容量上限，必須為正整數。滿載時未追蹤的鍵值僅受全路由上限約束。 |

內建失敗字首：`cdp_`、`stealth_descriptors`、`attach_shadow_patched`、`document_intercepted`、`html_automation_attr`、`agent:`、`bh_untrusted_activation`、`behavior:no_interaction`、`behavior:automated`、`bh_hidden_activation`、`bh_replayed`、`bh_malformed`。無論清單如何設定，`injected_globals`、`bh_touch_geometry` 與 `behavior:suspicious` 三個標記絕不會導致失敗或送審。檢查順序為：失敗字首、送審字首、單一 IP 農場規則，最後才是通過。

每次判定都會記錄一行 `cap verdict` 記錄，包含結果、原因與 capd 回報的所有標記。若有真實成員因某個內建字首失敗，請設為 `RISK_FAIL_DEFAULTS=false` 並在 `RISK_FAIL_PREFIXES` 中列出仍要保留的字首；若想改為將該標記送交審核，請再將它加入 `RISK_REVIEW_PREFIXES`。

## 網路與伺服器

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `TRUST_CLOUDFLARE` | `true` | 當代理層解析出的對端為 Cloudflare 邊緣節點時，改用 `CF-Connecting-IP`。 |
| `REQUIRE_CLOUDFLARE` | `false` | 除 `/healthz` 外，對所有未經 Cloudflare 的請求一律回應 `403`。 |
| `TRUSTED_PROXY_CIDRS` | 空 | 以逗號分隔、允許信任其 `X-Forwarded-For` 的網段，例如 `10.0.1.0/24`。單一 IP 會視為 /32 或 /128；無效條目會導致啟動中止。留空時信任所有私有網段對端。 |
| `WEB_HOST` | `0.0.0.0` | 監聽位址。 |
| `WEB_PORT` | `8080` | 監聽連接埠，`zeta-gate healthcheck` 亦使用此連接埠。 |

## 社群 `/kick`

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `KICK_MIN_DAYS` | `30` | 成員須在群組待滿此天數（依機器人觀測計）才可使用 `/kick`。 |
| `KICK_TARGET_MAX_DAYS` | `30` | 成員只能鎖定入群未滿此天數的帳號。 |
| `LEGACY_INITIATOR_ALLOWED` | `true` | 機器人未曾目擊入群紀錄的成員（在機器人進群前即已存在的成員）是否能以最長冷卻時間發起 `/kick`。 |

Bot API 不會提供成員入群日期，因此機器人只能從自身觀測到的入群紀錄起算資歷。說明文字中的「30 天」為固定寫死，不會隨這兩個變數變動。

## 內容審核

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `MODERATION_MODE` | `confirmed` | 未個別指定模式的群組所使用的預設值。`off`、`shadow`、`confirmed` 與 `enforce` 詳見[內容審核](moderation.md)。 |
| `MODERATION_MODE_OVERRIDES` | 未設定 | 以逗號分隔的 `chat_id:mode` 配對，例如 `-1001234567890:shadow,-1009876543210:enforce`。允許前後空白。留空時各群組皆使用預設模式。群組 ID 重複或配對格式錯誤時，程式會在啟動時發生錯誤。 |
| `GROUP_LANGUAGE` | `zh-TW` | 未個別指定語言的群組所使用的預設語言，套用於群組內的驗證提示與公開通知；管理員操作與管理員聊天室卡片維持 `zh-TW`。可選 `zh-TW`、`zh-CN`、`en`、`ja`、`ru`（不分大小寫）。允許前後空白，留空時使用 `zh-TW`。未知或無效值會導致啟動中止。 |
| `GROUP_LANGUAGE_OVERRIDES` | 未設定 | 以逗號分隔的 `chat_id:tag` 配對，例如 `-1001234567890:zh-CN,-1009876543210:ja`，為特定群組覆寫 `GROUP_LANGUAGE`（僅套用於群組內的驗證提示與公開通知；管理員操作與管理員聊天室卡片維持 `zh-TW`）。可選 `zh-TW`、`zh-CN`、`en`、`ja`、`ru`（不分大小寫）。允許前後空白，留空時各群組皆使用 `GROUP_LANGUAGE`。群組 ID 重複、配對格式錯誤或未知／無效語言標籤會導致啟動中止。 |
| `SHARED_CONFIRMATION_GROUPS` | 未設定 | 共用池以分號分隔，池內的群組 ID 以逗號分隔，例如 `-100111,-100222;-100333,-100444`。留空即停用。每池至少要有兩個不同且非零的 ID，且都須列在已明確設定的 `ALLOWED_CHAT_IDS` 中。任何 ID 皆不得重複出現，也不得為 `ADMIN_CHAT_ID`。共用池格式錯誤會導致啟動中止。 |
| `ADMIN_CHAT_ID` | 未設定 | 接收審核卡片的聊天室，例如私密管理員群組 `-1001234567890`。未設定時不發卡片，但 `enforce` 模式下卡片會直接發到群組內。 |

新成員加入受驗證保護的群組時，入群驗證提示一律先顯示群組設定的語言。若該成員的 Telegram `language_code` 對應到另一種支援的語言（若未提供或為不支援的語言則以英文處理），提示下方會附上該語言的第二段說明，驗證按鈕也會以雙語顯示；若對應語言與群組語言相同，則僅顯示單段群組語言與單語驗證按鈕。

給一般成員的私訊回覆（`/start`、`/help`、開啟 Mini App 按鈕、連結錯誤與已通過提示）會使用該則私訊附帶的 Telegram `language_code`，未提供時回退至該工作階段所屬群組的預設語言（無有效工作階段時，例如無參數 `/start`、`/help` 或無效／逾期連結，則回退至全域 `GROUP_LANGUAGE`）。後續在 Mini App 完成驗證後的通過／失敗私訊通知則採用工作階段所屬群組的預設語言。

Telegram 的 `/help` 回覆和私訊 `/start` 顯示的說明都採用 Rich Markdown，不附按鈕。一般群組的說明採用群組語言，指定的私密管理員聊天室則以正體中文顯示管理指令。機器人會在群組的原話題回覆，並排定 60 秒後刪除指令和回覆。只有 Telegram 明確拒絕富訊息格式時，才會在同一聊天室改用純文字重送。驗證連結（`/start v_…`）仍使用 HTML，需要驗證時保留開啟 Mini App 的按鈕。

驗證 Mini App 會依簽章過的 `initData` `language_code` 決定初始顯示語言，套用與入群驗證提示相同的語言對應規則；但未提供或為不支援的語言時，會回退至該工作階段所屬群組的預設語言（`GROUP_LANGUAGE_OVERRIDES` 或全域 `GROUP_LANGUAGE`），而非固定為英文。頁面上的語言切換器可讓成員在該次驗證工作階段內覆寫初始語言；所選語言僅存於瀏覽器的 `sessionStorage`，並透過 `X-Gate-Lang` 請求標頭傳送給伺服器，讓 API 的狀態與錯誤訊息同步以所選語言顯示。疑難排解頁（`/help`）則依 `?lang=<tag>` 查詢參數決定語言（未提供或不支援時預設為 `zh-TW`），同樣提供頁面內語言切換。

## 決策 AI

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `LLM_MODE` | `off` | `off`、`shadow` 或 `assist`。即使使用 `shadow`，Gemini 也會收到符合判讀條件的完整原文與連結，包含隱藏網址和文中的敏感資料。詳見[決策 AI](decision-ai.md)。 |
| `LLM_PROVIDER` | `gemini` | 主要供應商可選 `gemini` 或 `openai`。若只指定備援，另一家會成為主要供應商。 |
| `LLM_BIO_CHAT_IDS` | 空白 | 允許 Gemini 在發出直接入群驗證提示前及管理員移除成員後，接收完整簡介原文，包含連結與個資。移除成員後判讀發言時也可附上完整簡介。須啟用 `ACCOUNT_SCAN=true`。詳見[隱私說明](privacy.md#個人檔案與媒體判讀)。 |
| `LLM_MEDIA_CHAT_IDS` | 空白 | 允許將原始媒體內容和說明文字送給 Gemini。影子模式也會傳送資料，詳見[隱私說明](privacy.md)。 |
| `LLM_BAN_CHAT_IDS` | 空白 | 允許 Gemini 高分且有獨立佐證時永久封鎖。須同時使用 `LLM_MODE=assist` 和實際生效的 `enforce` 審核模式。 |
| `LLM_FALLBACK_PROVIDER` | 兩欄皆未設定時為 `openai` | 必須與主要供應商不同。明確設為空字串或只指定主要供應商時，停用備援。 |
| `LLM_DELETE_THRESHOLD` | `0.7942142`（gemini）、`0.72`（openai） | 主要供應商的刪除門檻，範圍為 0 至 1。留空即使用校準後的預設值。 |
| `LLM_REVIEW_THRESHOLD` | `0.60` | 主要供應商的審核門檻；不得高於刪除門檻。備援供應商一律使用各自預設值。 |
| `OPENAI_API_KEY` | 未設定 | 使用 OpenAI 作為主要或備援供應商，或需要廣告模式學習的詞句與特徵提案時必填。 |
| `GEMINI_API_KEY` | 未設定 | 當 Gemini 為主要或備援供應商時必填。透過標頭傳送，絕不出現在網址中。 |
| `LLM_DAILY_CALLS` | `300` | 每個 UTC 日的對外呼叫上限（所有供應商合計）。快取命中不計入額度。設為 `0` 以下則不發出任何呼叫。 |
| `LLM_TIMEOUT_MS` | `1500` | 單次呼叫的毫秒時限，限制在 1 至 60000 之間。每次判定為每家已設定的供應商各保留一次呼叫時限，另加共 250 ms 供本機處理。 |
| `LLM_COMBINE` | `single` | 可接受 `single`、`and`、`or` 與 `mean`，但目前僅實作 `single`；其他值會記錄警告並改為執行單一供應商（搭配備援供應商）。 |

三份選用清單都以逗號分隔負數群組 ID。主要供應商須為 Gemini，來源群須在允許範圍內、開啟審核及決策 AI，並設定獨立的管理群。資料傳送與處分權限分別設定，不影響共用的人工黑名單。

既有環境要切換順序，請設定 `LLM_PROVIDER=gemini` 和 `LLM_FALLBACK_PROVIDER=openai`。自訂門檻會套用到新的主要供應商，切換時請一併檢查。若 OpenAI 金鑰只供廣告模式學習使用，請設為 `LLM_FALLBACK_PROVIDER=`。

若 `LLM_MODE` 非 `off` 但缺少主要供應商金鑰，AI 會維持關閉並記錄警告。沒有可用金鑰的備援供應商則會在記錄警告後略過。

只有一個符合教學條件的共用池，且以 Gemini 為主要供應商並採用 `assist` 時，池內的 `confirmed` 和 `enforce` 群組也會啟用[移除成員後自動教學](moderation.md#移除成員後自動教學)。啟用前請確認[近 48 小時暫存與送交 Google 的資料範圍](privacy.md)。

## 廣告模式學習

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `LEARNER_PROFILE_LOOKUPS_PER_HOUR` | `180` | 入群時查詢、一般查詢與各類抽樣共用的每小時個人檔案查詢額度。設為 `0` 時停用查詢。 |
| `LEARNER_TRUSTED_SAMPLE_PER_DAY` | `120` | 可信任成員抽樣、姓名審核補抽與[現有成員對照補抽](pattern-learner.md#現有成員對照補抽)共用的每日上限，跨群按 UTC 日計算。明訂的值（例如 `30`）優先於預設值。設為 `0` 時停用三種抽樣。 |
| `LEARNER_NEW_ACCOUNT_ID_CUTOFF` | `8000000000` | 正整數。學習器在挖掘時，會把 Telegram 使用者 ID 大於或等於此值的帳號視為「新帳號」特徵。 |
| `JOIN_RULES` | `auto` | `auto` 允許啟用規則。學習器執行時，已啟用的規則可在 Enforce 或 Confirmed 群組執行封鎖，但 `ADMIN_CHAT_ID` 必須指向來源群組以外的聊天室。未設定這類管理員聊天室時，規則命中只供觀察。`shadow` 只記錄可能命中，且拒絕啟用規則。`off` 會停用入群規則（不挖掘、不記錄命中、不封鎖）。本機挖掘、入群時的個人檔案收集與封鎖都需要 `LEARNER_MODE=on`。其他值會導致啟動中止。 |
| `JOIN_RULE_RAID_BAN_CEILING` | `50` | 正整數。一條規則在最近 60 分鐘內，跨群組於突襲期間永久封鎖的不同帳號數達到此值時，就會暫停。 |

`LEARNER_MODE=on` 且 `JOIN_RULES` 為 `auto` 或 `shadow` 時，即使沒有 `OPENAI_API_KEY`，本機的學習擷取與入群規則挖掘仍會執行。AI 詞句與特徵提案則需要 `ADMIN_CHAT_ID` 和 `OPENAI_API_KEY`。

[本機自學回饋](pattern-learner.md#本機自學回饋)需要 `LEARNER_MODE=on`、獨立的管理員聊天室，以及 Confirmed 或 Enforce 模式，不需要 OpenAI 金鑰。`LEARNER_PROFILE_SIGNALS=on` 啟用巡查排序的個人檔案回饋，另設 `JOIN_RULES=auto` 時，需驗證的直接入群也可送審或依[自學姓名模式](pattern-learner.md#自學姓名模式)自動封鎖。只有 `LLM_MODE=assist` 時，訊息回饋才可沿用已有的 Gemini 文字分數輔助送審。

預設每小時 180 次查詢，其中六分之一（30 次）保留給抽樣。提高每日上限不會改變每小時額度或 Telegram 限速後的等待方式。每小時額度至少為 2 且啟用抽樣時，各類抽樣共用至少一個保留名額。保留比例的計算方式與個人檔案查詢的優先順序，請見[廣告模式學習設定](pattern-learner.md)。

### 本機頭貼風格辨識

機器人預設不下載頭貼。要啟用[頭貼風格提示](pattern-learner.md#頭貼風格)，請先閱讀 OpenRAIL 授權條款，自行下載指定版本的 [deepghs/anime_real_cls 模型](https://huggingface.co/deepghs/anime_real_cls/blob/097a6c1e9e62866a435810c883a45a7cb2c7077d/mobilenetv3_v1.4_dist/model.onnx)。儲存庫與容器映像檔都不含模型權重。請將模型以一般檔案存為 `avatar-style.onnx`，放在 `DB_PATH` 指定的資料庫同一目錄，再重新啟動機器人。載入前會核對 SHA-256 `c02d68cc7f56dbcbcd4f41a10df190385c1f963f22c4eefb8d162869800ed3b0`。載入失敗就略過縮圖。Linux 版會在載入前停用程序的核心傾印。請使用未啟用磁碟交換空間的主機，避免影像寫入磁碟。

請設定 `LEARNER_MODE=on` 和 `LEARNER_PROFILE_SIGNALS=on`。即時提示需要個人檔案查詢程序，須將 `LEARNER_PROFILE_LOOKUPS_PER_HOUR` 設為正數，並啟用入群規則或提供有效的學習器憑證。僅限允許服務且已啟用審核的群組，排除管理員聊天室與個人檔案歸因測試群。

## 儲存與記錄

| 名稱 | 預設值 | 說明 |
|---|---|---|
| `DB_PATH` | `/data/gate.db` | SQLite 檔案路徑。若上層目錄不存在會自動建立。 |
| `LOG_LEVEL` | `INFO` | 可選 `NOTSET`、`DEBUG`、`INFO`、`WARN`、`WARNING`、`ERROR`、`FATAL`、`CRITICAL`。 |

記錄會輸出至標準輸出（stdout），且僅包含此 crate 自身的事件；第三方函式庫可能洩漏請求網址的傳輸層記錄不會輸出。設定傾印中的機密資訊亦會遮蔽處理。
