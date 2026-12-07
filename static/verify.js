"use strict";

(function () {
  const tg = window.Telegram && window.Telegram.WebApp;
  const $ = (id) => document.getElementById(id);
  const subtitle = $("subtitle");
  const statusEl = $("status");
  const timerEl = $("timer");
  const actions = $("actions");
  const retryBtn = $("retry");
  const reviewBtn = $("review");
  const slot = $("widget-slot");

  const I18N = {
    "initial-state": "我不是機器人",
    "verifying-label": "驗證中…",
    "solved-label": "驗證完成",
    "error-label": "發生錯誤，請重試",
    "required-label": "請先完成驗證",
    "troubleshooting-label": "疑難排解",
    "group-aria-label": "Cap 真人驗證",
    "verify-aria-label": "點擊以確認你是真人",
    "verifying-aria-label": "正在確認你是真人，請稍候",
    "verified-aria-label": "已確認你是真人，可以繼續了",
    "error-aria-label": "發生錯誤，請重試",
  };

  let pageToken = null;
  let deadline = 0;
  let timerHandle = null;
  let widget = null;
  let errors = 0;
  let finished = false;
  let submitting = false;
  let stallTimer = null;
  // Cap can start solving and then stall without ever firing an error event; offer help anyway.
  const STALL_MS = 45000;

  function setStatus(text, kind) {
    statusEl.textContent = text || "";
    statusEl.className = "status" + (kind ? " " + kind : "");
  }

  function haptic(type) {
    try {
      tg && tg.HapticFeedback && tg.HapticFeedback.notificationOccurred(type);
    } catch (_) {}
  }

  function finish(text, kind, closeAfter) {
    finished = true;
    clearTimeout(stallTimer);
    setStatus(text, kind);
    actions.hidden = true;
    timerEl.textContent = "";
    if (timerHandle) clearInterval(timerHandle);
    if (widget) widget.remove();
    if (closeAfter && tg) setTimeout(() => tg.close(), closeAfter);
  }

  async function post(path, body) {
    const res = await fetch(path, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      credentials: "omit",
    });
    let data = {};
    try {
      data = await res.json();
    } catch (_) {}
    if (!res.ok) {
      const err = new Error(data.message || "伺服器暫時無法處理，請稍後再試。");
      err.code = data.error || String(res.status);
      err.status = res.status;
      throw err;
    }
    return data;
  }

  function startTimer(seconds) {
    deadline = Date.now() + seconds * 1000;
    const tick = () => {
      const left = Math.max(0, Math.round((deadline - Date.now()) / 1000));
      const m = Math.floor(left / 60);
      const s = String(left % 60).padStart(2, "0");
      timerEl.textContent = left > 0 ? `剩餘時間 ${m}:${s}` : "";
      if (left <= 0 && !finished) finish("驗證已逾時，請回到 Telegram 重新開始。", "bad", 0);
    };
    tick();
    timerHandle = setInterval(tick, 1000);
  }

  function mountWidget() {
    if (widget) widget.remove();
    widget = document.createElement("cap-widget");
    widget.setAttribute("data-cap-api-endpoint", `/cap/${pageToken}/`);
    // Our own help page: the default link would carry diagnostics to a third party.
    widget.setAttribute("data-cap-troubleshooting-url", `${location.origin}/help`);
    for (const [key, value] of Object.entries(I18N)) {
      widget.setAttribute(`data-cap-i18n-${key}`, value);
    }
    widget.addEventListener("solve", (event) => submit(event.detail.token));
    widget.addEventListener("error", async (event) => {
      if (finished) return;
      clearTimeout(stallTimer);
      errors += 1;
      const detail = (event && event.detail && (event.detail.message || event.detail.code)) || "";
      console.warn("cap error", detail);
      // The proxy refuses work for sessions that already ended; say so instead of looping.
      if (await checkState()) return;
      setStatus("驗證沒有完成，請按「重新驗證」再試一次。", "bad");
      actions.hidden = false;
      reviewBtn.hidden = errors < 2;
    });
    // Re-armed on every progress event: only a solve that started and then went quiet counts as stalled.
    widget.addEventListener("progress", armStallWatch);
    clearTimeout(stallTimer);
    slot.appendChild(widget);
  }

  function armStallWatch() {
    clearTimeout(stallTimer);
    stallTimer = setTimeout(() => {
      if (finished || submitting) return;
      setStatus("驗證好像沒有反應，可以按「重新驗證」，或請管理員協助。", "bad");
      actions.hidden = false;
      retryBtn.hidden = false;
      reviewBtn.hidden = false;
    }, STALL_MS);
  }

  async function checkState() {
    try {
      const data = await post("/api/state", { pt: pageToken });
      if (data.status === "review") {
        finish("已轉交管理員確認，請回到群組等待。", "", 0);
        return true;
      }
      return false;
    } catch (err) {
      if (err.status === 410 || err.status === 403) {
        finish(err.message, "bad", 0);
        return true;
      }
      return false;
    }
  }

  async function submit(token) {
    if (finished || submitting) return;
    submitting = true;
    clearTimeout(stallTimer);
    setStatus("正在確認結果…");
    try {
      const data = await post("/api/complete", { pt: pageToken, token });
      if (finished) return;
      if (data.status === "passed") {
        haptic("success");
        finish("✅ 驗證成功！可以回到群組聊天了。", "ok", 2500);
      } else if (data.status === "review") {
        finish(data.message || "已轉交管理員確認，請回到群組等待。", "", 0);
      } else if (data.status === "failed") {
        haptic("error");
        finish(data.message || "沒有通過驗證。", "bad", 0);
      } else {
        errors += 1;
        setStatus(data.message || "驗證沒有成功，請再試一次。", "bad");
        actions.hidden = false;
        reviewBtn.hidden = errors < 2;
        mountWidget();
      }
    } catch (err) {
      if (finished) return;
      if (err.status === 410) {
        finish(err.message, "bad", 0);
        return;
      }
      errors += 1;
      setStatus(err.message, "bad");
      actions.hidden = false;
      reviewBtn.hidden = errors < 2;
    } finally {
      submitting = false;
    }
  }

  retryBtn.addEventListener("click", () => {
    setStatus("");
    mountWidget();
  });

  reviewBtn.addEventListener("click", async () => {
    reviewBtn.disabled = true;
    try {
      const data = await post("/api/review", { pt: pageToken });
      finish(data.message || "已通知管理員協助，請回到群組等待。", "", 0);
    } catch (err) {
      setStatus(err.message, "bad");
      reviewBtn.disabled = false;
    }
  });

  const safe = (fn) => { try { return fn(); } catch (_) { return null; } };
  const safeStr = (fn) => { const v = safe(fn); return typeof v === "string" ? v.slice(0, 200) : null; };

  // Measure a Telegram host round trip via telegram-web-app.js, bounded by timeoutMs.
  function probeEvent(req, rawEv, appEv, timeoutMs) {
    return new Promise((resolve) => {
      const wv = window.Telegram && window.Telegram.WebView;
      if (!wv || typeof wv.postEvent !== "function") return resolve(null);
      const bus = typeof wv.onEvent === "function" ? wv : tg;
      const ev = bus === wv ? rawEv : appEv;
      if (!bus || typeof bus.onEvent !== "function") return resolve(null);
      const now = () => (window.performance && typeof window.performance.now === "function" ? window.performance.now() : Date.now());
      const start = now();
      let settled = false;
      const done = (ms) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        // Defer offEvent so Telegram.WebView's listener array is not spliced mid-dispatch.
        Promise.resolve().then(() => safe(() => typeof bus.offEvent === "function" && bus.offEvent(ev, onReply)));
        resolve(ms);
      };
      const onReply = () => done(Math.max(0, Math.round(now() - start)));
      const timer = setTimeout(() => done(null), timeoutMs);
      try {
        bus.onEvent(ev, onReply);
        wv.postEvent(req, (err) => { if (err) done(null); });
      } catch (_) { done(null); }
    });
  }

  // Collect client environment signals for server-side baseline logging (report-only).
  async function collectEnv() {
    const [theme_rt_ms, viewport_rt_ms] = await Promise.all([
      probeEvent("web_app_request_theme", "theme_changed", "themeChanged", 600),
      probeEvent("web_app_request_viewport", "viewport_changed", "viewportChanged", 600),
    ]);
    return {
      platform: safeStr(() => tg.platform),
      version: safeStr(() => tg.version),
      ua: safeStr(() => navigator.userAgent),
      bridge: {
        proxy: Boolean(safe(() => window.TelegramWebviewProxy && typeof window.TelegramWebviewProxy.postEvent === "function")),
        external_notify: Boolean(safe(() => window.external && typeof window.external.notify === "function")),
        webkit: Boolean(safe(() => window.webkit && window.webkit.messageHandlers)),
      },
      iframe: safe(() => window.parent !== window),
      ancestor: safeStr(() => location.ancestorOrigins && location.ancestorOrigins[0]),
      theme_rt_ms,
      viewport_rt_ms,
      touch: safe(() => (typeof navigator.maxTouchPoints === "number" ? navigator.maxTouchPoints > 0 : null)),
      dpr: safe(() => (typeof window.devicePixelRatio === "number" && Number.isFinite(window.devicePixelRatio) ? window.devicePixelRatio : null)),
    };
  }

  async function init() {
    const sid = new URLSearchParams(location.search).get("sid");
    if (tg) {
      try {
        tg.ready();
        tg.expand();
      } catch (_) {}
    }
    if (!tg || !tg.initData) {
      subtitle.textContent = "請從 Telegram 裡的「開始驗證」按鈕開啟這個頁面。";
      return;
    }
    if (!sid) {
      subtitle.textContent = "驗證連結不完整，請回到 Telegram 重新開啟。";
      return;
    }
    try {
      const env = await collectEnv();
      const data = await post("/api/session", { sid, initData: tg.initData, env });
      pageToken = data.pt;
      const who = data.userName ? `${data.userName}，` : "";
      subtitle.textContent = `${who}你正在加入「${data.chatTitle || "群組"}」。勾選下方方塊，幾秒鐘就能完成。`;
      if (data.status === "review") {
        finish("已轉交管理員確認，請回到群組等待。", "", 0);
        return;
      }
      startTimer(data.expiresIn || 0);
      if (!customElements.get("cap-widget")) {
        setStatus("驗證元件載入失敗，請檢查網路後重新開啟。", "bad");
        actions.hidden = false;
        retryBtn.hidden = true;
        reviewBtn.hidden = false;
        return;
      }
      mountWidget();
    } catch (err) {
      subtitle.textContent = err.message;
    }
  }

  init();
})();
