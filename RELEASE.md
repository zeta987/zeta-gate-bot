# zeta-gate v0.1.2

An ad account comes back under a different name with the same ending. Once your moderators have rejected enough similar accounts, zeta-gate can recognise that ending and ban the next eligible direct joiner who uses it. Name matching runs locally and needs no extra model call.

## What changed

- **Name patterns.** The bot learns from the group's last 30 days of rejections. A matching legitimate account or moderator clearance vetoes the pattern.
- **Exact emoji rules.** These need independent evidence, at least 72 hours in shadow and new matches before they activate.
- **Review prompts for similar cases.** A combination of two separate traits in one person's profile, or a message similar to a known ad, may send a case to moderators. Neither can trigger automatic action directly.
- **Learning report.** Run `/learned feedback` in the review chat to see what counts towards a pattern and how many people were blocked.
- **Search sweep results offline.** When a sweep finds candidates, the bot tries to send a private `sweep.html` report. Find the account there, then return to its Telegram card to act. A sweep never removes anyone automatically. If you install the optional avatar style model, its hints help order tied candidates.

## Before upgrading

Learning is off by default. Name patterns can issue permanent bans when all of these apply.

- `LEARNER_MODE=on` and `LEARNER_PROFILE_SIGNALS=on`
- `JOIN_RULES=auto`
- a separate admin chat
- `confirmed` or `enforce` mode

There is no 72-hour wait for names, so **past decisions can ban the next eligible direct joiner as soon as you upgrade**. This feature does not ban existing members in bulk.

Set `JOIN_RULES=shadow` if you want to review the results first. It holds bans from learned join rules and name patterns, while other protections keep their own settings. Use `/unban` to reverse a mistake. Deleted messages cannot be restored.

`LEARNER_TRUSTED_SAMPLE_PER_DAY` now defaults to 120 across all groups, up from 30. Explicit values still apply.

[Command tables](https://github.com/zeta987/zeta-gate-bot/blob/v0.1.2/README.md#commands) ·
[Changelog and upgrade notes](https://github.com/zeta987/zeta-gate-bot/blob/v0.1.2/CHANGELOG.md)

---

<details open>
<summary><b>正體中文</b></summary>

廣告帳號常換了新名字又直接進群，全名雖然不同，詞尾或命名型態卻照舊。開啟學習後，zeta-gate 會從同群近 30 天內、還在驗證就被管理員透過機器人拒絕並移除的紀錄找出姓名規律。比對全在本機完成，不用另外呼叫 AI。

## 本版重點

- **查看自學統計。** 在審核群輸入 `/learned feedback`，就能查看自己也管理的來源群，了解可採計的拒絕帳號數、合格對照帳號數，以及遭姓名規律封鎖的帳號數。只要有合格對照或放行過的帳號符合條件，該規律就不會採用，機器人自己封鎖的帳號也不會計入支持。
- **分清封鎖與送審。** 姓名規律不須等 72 小時，達標就可能永久封鎖符合的直接入群帳號。精確姓名表情符號與 Telegram 狀態分開學習，兩者都須搭配獨立佐證、至少 72 小時影子觀察與新命中紀錄。相似訊息與個人檔案組合只送審，選用的本機頭貼風格提示僅供卡片參考與巡查同分排序，不會觸發送審或封鎖。
- **巡查附上離線報告。** 巡查找到候選人時，機器人會嘗試附上可離線搜尋的唯讀報告 `sweep.html`，查完再回 Telegram 原審核卡處理。巡查不會自動移除成員，報告含成員資料，請勿轉傳。

## 升級前請確認

學習功能預設關閉。若群組同時符合以下條件，過去的拒絕紀錄升級後會立即生效，**下一位符合條件的直接入群成員可能遭永久封鎖**。既有成員不會被補封。

- 已設定 `LEARNER_MODE=on`、`LEARNER_PROFILE_SIGNALS=on`、`JOIN_RULES=auto`
- 設有獨立的管理員聊天室
- 來源群使用 `confirmed` 或 `enforce` 模式

若不希望這些學到的入群規則執行封鎖，請改設 `JOIN_RULES=shadow`，其他功能仍照原設定運作。誤判可用 `/unban` 解封，但已刪訊息無法復原。

所有群組共用的每日抽樣上限 `LEARNER_TRUSTED_SAMPLE_PER_DAY` 預設從 30 改為 120，自訂值不變。

[指令表](https://github.com/zeta987/zeta-gate-bot/blob/v0.1.2/README.zh-TW.md#指令) ·
[變更紀錄與升級說明](https://github.com/zeta987/zeta-gate-bot/blob/v0.1.2/CHANGELOG.zh-TW.md)

</details>
