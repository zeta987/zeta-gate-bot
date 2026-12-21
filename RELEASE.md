# zeta-gate v0.1.1

Moderators can now teach the bot an ad in one step, scan a group with one command and manage several
groups from a private review chat. **Manual teaching works without a decision API key.**

## What changed

- **One sample, one ID.** Reply to a sample with `/teachall`, paste a URL, username or text after the
  command, or put it first in a media caption. The bot saves local blacklist and teaching fingerprints
  together. A URL submitted on its own becomes a destination rule. A link inside a longer ad stays part
  of that example. Use `/teachall list` to find its ID and `/teachall remove <id>` to withdraw it.
- **Find an example after chat history is cleared.** Try `/teachall list example.org` or search for a
  phrase. The current review group owner can open a saved original in a private chat with the bot.
  Older entries that only have fingerprints may require the full text, URL or handle.
- **Review a group in one pass.** Run `/sweep` in the review chat and pick a group. The bot checks
  members it has observed and sends cards only for batches with candidates. In private supergroups,
  buttons on the summary jump to the original cards. A scan alone never removes anyone.
- **Resolve members safely.** The review group owner can use `/kick` across groups. A single user ID
  triggers a permanent ban only when the checks identify exactly one eligible group. In a managed
  supergroup, a moderator can identify an unknown username through Telegram's private user picker
  and confirm the account before banning.
- **Protect busy groups.** Raid mode handles bursts of joins. Verification prompts and the Mini App
  support English, Traditional Chinese, Simplified Chinese, Japanese and Russian. Delayed message
  cleanup now respects Telegram's retry delay independently in each chat.

## Before upgrading

- **Check ban behavior.** Removing a member through a verification prompt is now permanent. Two
  qualifying timeouts without starting verification in the same group within seven days also result
  in a permanent ban. Review `JOIN_RULES` if the pattern learner is enabled. Use `shadow` to observe
  learned join rules without enforcing them.
- **Review shared teaching.** The private review group owner needs one configured pool with at least
  two managed groups. If you ran an interim build, existing entries retain their original uses.
  Typing `/blacklist`, `/black` or `/teach` only displays migration guidance. Withdrawing an
  example does not undo an earlier ban.
- **Check data sharing.** Decision AI remains off by default. With Gemini scoring enabled,
  `/teachall` can send the selected material to Google. Without scoring, exact blacklist matches
  can still trigger a ban. An exact match on a newly taught promotional bio without a link or
  handle goes to review only.
- **Protect the database and its backups.** New manual and automatic samples retain readable text,
  bios, URLs and media captions in SQLite. Attachments keep fingerprints only. Clearing Telegram
  history does not erase saved samples. No old material is backfilled automatically.
  [Inspect older entries](https://github.com/zeta987/zeta-gate-bot/blob/v0.1.1/docs/moderation.md#host-maintenance-and-manual-nominations)
  before applying any recovery.

[Command tables](https://github.com/zeta987/zeta-gate-bot/blob/v0.1.1/README.md#commands) ·
[Changelog and upgrade notes](https://github.com/zeta987/zeta-gate-bot/blob/v0.1.1/CHANGELOG.md)

---

<details open>
<summary><b>正體中文</b></summary>

新版可用一條指令教機器人辨識廣告，也能在私密審核群選群巡查、管理多個群組。**手動教學不需要決策 API 金鑰。**

## 本版重點

- **一份素材，一個編號。** 用 `/teachall` 回覆廣告、在指令後貼上網址、帳號或文案，或把指令放在媒體說明開頭。
  機器人會同時保存黑名單與教學特徵。單獨提交網址會把該網址列為比對目標。貼上整段廣告時，文中的連結只算這份素材的一部分。
  用 `/teachall list` 查編號，再用 `/teachall remove 編號` 撤回整份素材。
- **清除聊天紀錄後仍能搜尋。** 用 `/teachall list example.org` 搜尋網址，也可以輸入文案片段。
  現任審核群群主能在與機器人的私訊中查看已保存的原文。只有指紋的舊樣本可能需要完整文案、網址或帳號才能找到。
- **選好群就能自動巡完。** 在審核群輸入 `/sweep` 後選群，機器人會巡查曾見過的成員，只為有候選人的批次發出審核卡。
  私密超級群組的摘要附有按鈕，點一下就能回到原卡。巡查本身不會移除成員。
- **跨群管理與私訊選人。** 審核群群主可跨群使用 `/kick`。只提供使用者 ID 時，必須確認只有一個可處置的來源群才會永久封鎖。
  在受管超級群組遇到陌生帳號時，管理員可透過 Telegram 私訊選人，核對帳號後再確認封鎖。
- **因應大量入群。** 突襲模式可處理短時間內的大量入群。驗證提示和 Mini App 支援正體中文、簡體中文、英文、日文及俄文。
  延遲刪訊遇到 Telegram 限流時，各群會依指定秒數分別等候。

## 升級前請確認

- **永久封鎖條件。** 從驗證提示移除成員會永久封鎖。同一成員在同一群組七天內有兩次符合條件的未開始驗證逾時，也會永久封鎖。
  如果已啟用模式學習，請檢查 `JOIN_RULES`。只想觀察入群規則時可設為 `shadow`。
- **共用教學。** 請設定一個包含至少兩個受管群組的共用池，由私密審核群群主操作。曾使用開發版的部署會保留既有樣本的原用途。
  輸入 `/blacklist`、`/black` 或 `/teach` 只會顯示遷移提示，不會重新提交內容。撤回樣本不會解除先前的封鎖。
- **資料傳送。** 決策 AI 預設關閉。啟用 Gemini 評分時，`/teachall` 可能會把選取的素材送交 Google。
  沒有評分時，精確命中黑名單仍可能觸發封鎖。若新教學的廣告文案未含網址或帳號，入群簡介全文相符時只會送審。
- **請保護資料庫與備份。** 手動與自動收錄的新樣本會在 SQLite 保存可讀的文字、簡介、網址及媒體說明。附件本體只留指紋。
  清除 Telegram 聊天紀錄不會刪除已保存的樣本。系統不會自動回填舊資料，補建前可先[唯讀檢查舊樣本](https://github.com/zeta987/zeta-gate-bot/blob/v0.1.1/docs/zh-TW/moderation.md#主機維運與人工提名)。

[指令表](https://github.com/zeta987/zeta-gate-bot/blob/v0.1.1/README.zh-TW.md#指令) ·
[變更紀錄與升級說明](https://github.com/zeta987/zeta-gate-bot/blob/v0.1.1/CHANGELOG.zh-TW.md)

</details>
