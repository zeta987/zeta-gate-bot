"use strict";

(function () {
  const tg = window.Telegram && window.Telegram.WebApp;
  const $ = (id) => document.getElementById(id);
  const langBar = $("lang-bar");
  const langSelect = $("lang-select");
  const loader = $("loader");
  const content = $("content");
  const subtitle = $("subtitle");
  const statusEl = $("status");
  const timerEl = $("timer");
  const actions = $("actions");
  const retryBtn = $("retry");
  const reviewBtn = $("review");
  const slot = $("widget-slot");

  const SUPPORTED_LANGS = ["zh-TW", "zh-CN", "en", "ja", "ru"];
  const DEFAULT_LANG = "zh-TW";
  const LANG_STORAGE_PREFIX = "zeta_gate_lang_";

  let catalog = null;
  let sid = null;
  let currentLang = null;
  let revealed = false;
  let subtitleRender = null;
  let statusState = null;

  let pageToken = null;
  let deadline = 0;
  let timerHandle = null;
  let widget = null;
  let errors = 0;
  let finished = false;
  let submitting = false;
  let solving = false;
  let stallTimer = null;
  // Cap can start solving and then stall without ever firing an error event; offer help anyway.
  const STALL_MS = 45000;

  function normalizeLang(value) {
    if (typeof value !== "string") return null;
    const lower = value.trim().toLowerCase();
    for (const tag of SUPPORTED_LANGS) {
      if (tag.toLowerCase() === lower) return tag;
    }
    return null;
  }

  function storageKey(sessionId) {
    return sessionId ? `${LANG_STORAGE_PREFIX}${sessionId}` : null;
  }

  function readSavedLang(sessionId) {
    const key = storageKey(sessionId);
    if (!key) return null;
    try {
      return normalizeLang(window.sessionStorage.getItem(key));
    } catch (_) {
      return null;
    }
  }

  function writeSavedLang(sessionId, lang) {
    const key = storageKey(sessionId);
    if (!key) return;
    try {
      window.sessionStorage.setItem(key, lang);
    } catch (_) {}
  }

  function t(key, params, lang) {
    const code = lang || currentLang || DEFAULT_LANG;
    const table = (catalog && (catalog[code] || catalog[DEFAULT_LANG])) || null;
    const raw = table && Object.prototype.hasOwnProperty.call(table, key) ? table[key] : "";
    if (!params) return raw;
    return raw.replace(/\{([a-zA-Z0-9_]+)\}/g, (match, name) =>
      Object.prototype.hasOwnProperty.call(params, name) ? String(params[name]) : match
    );
  }

  async function loadCatalog() {
    try {
      const res = await fetch("/static/i18n.json", { credentials: "omit" });
      if (!res.ok) return null;
      const data = await res.json();
      return data && typeof data === "object" ? data : null;
    } catch (_) {
      return null;
    }
  }

  function applyStaticTranslations() {
    const nodes = document.querySelectorAll("[data-i18n]");
    for (const node of nodes) {
      const key = node.getAttribute("data-i18n");
      if (key) node.textContent = t(key);
    }
  }

  function renderSubtitle() {
    subtitle.textContent = subtitleRender ? subtitleRender() : "";
  }

  function setSubtitle(render) {
    subtitleRender = render || null;
    renderSubtitle();
  }

  function renderStatus() {
    const text = statusState && statusState.render ? statusState.render() : "";
    const kind = statusState && statusState.kind ? statusState.kind : "";
    statusEl.textContent = text;
    statusEl.className = "status" + (kind ? " " + kind : "");
  }

  function setStatus(render, kind) {
    statusState = render ? { render, kind: kind || "" } : null;
    renderStatus();
  }

  function errRenderer(err) {
    const serverMessage = err && err.serverMessage;
    return () => serverMessage || t("err_server");
  }

  function buildLangSwitch() {
    if (!langSelect || !catalog || langSelect.options.length > 0) return;
    for (const tag of SUPPORTED_LANGS) {
      const opt = document.createElement("option");
      opt.value = tag;
      opt.textContent = t("lang_name", null, tag) || tag;
      langSelect.appendChild(opt);
    }
    langSelect.addEventListener("change", () => {
      const chosen = normalizeLang(langSelect.value);
      if (!chosen || chosen === currentLang) return;
      setLanguage(chosen, true);
    });
  }

  function setLanguage(lang, persist) {
    currentLang = normalizeLang(lang) || DEFAULT_LANG;
    if (persist) writeSavedLang(sid, currentLang);
    document.documentElement.lang = currentLang;
    document.title = t("page_title") || "zeta-gate";
    buildLangSwitch();
    if (langSelect) {
      langSelect.value = currentLang;
      langSelect.setAttribute("aria-label", t("lang_switch_label"));
    }
    applyStaticTranslations();
    renderSubtitle();
    renderStatus();
    if (deadline > 0 && !finished) updateTimer();
    if (widget && !finished) {
      if (!submitting && !solving) {
        mountWidget();
      } else {
        applyWidgetAttrs(widget);
      }
    }
    if (!revealed) {
      revealed = true;
      if (loader) loader.hidden = true;
      if (langBar && catalog) langBar.hidden = false;
      if (content) content.hidden = false;
    }
  }

  function haptic(type) {
    try {
      tg && tg.HapticFeedback && tg.HapticFeedback.notificationOccurred(type);
    } catch (_) {}
  }

  function finish(render, kind, closeAfter) {
    finished = true;
    solving = false;
    clearTimeout(stallTimer);
    setStatus(render, kind);
    actions.hidden = true;
    timerEl.textContent = "";
    if (timerHandle) clearInterval(timerHandle);
    if (widget) {
      widget.remove();
      widget = null;
    }
    if (closeAfter && tg) setTimeout(() => tg.close(), closeAfter);
  }

  async function post(path, body) {
    const headers = { "Content-Type": "application/json" };
    if (currentLang) headers["X-Gate-Lang"] = currentLang;
    const res = await fetch(path, {
      method: "POST",
      headers,
      body: JSON.stringify(body),
      credentials: "omit",
    });
    let data = {};
    try {
      data = await res.json();
    } catch (_) {}
    if (!res.ok) {
      const serverMessage = typeof data.message === "string" && data.message ? data.message : null;
      const err = new Error(serverMessage || t("err_server"));
      err.serverMessage = serverMessage;
      err.code = data.error || String(res.status);
      err.status = res.status;
      throw err;
    }
    return data;
  }

  function updateTimer() {
    const left = Math.max(0, Math.round((deadline - Date.now()) / 1000));
    const m = Math.floor(left / 60);
    const s = String(left % 60).padStart(2, "0");
    timerEl.textContent = left > 0 ? t("timer_remaining", { m, s }) : "";
    if (left <= 0 && !finished) finish(() => t("status_timeout"), "bad", 0);
  }

  function startTimer(seconds) {
    deadline = Date.now() + seconds * 1000;
    if (timerHandle) clearInterval(timerHandle);
    updateTimer();
    timerHandle = setInterval(updateTimer, 1000);
  }

  function applyWidgetAttrs(el) {
    const lang = currentLang || DEFAULT_LANG;
    // Our own help page: the default link would carry diagnostics to a third party.
    el.setAttribute("data-cap-troubleshooting-url", `${location.origin}/help?lang=${encodeURIComponent(lang)}`);
    const labels = {
      "initial-state": t("cap_initial_state"),
      "verifying-label": t("cap_verifying_label"),
      "solved-label": t("cap_solved_label"),
      "error-label": t("cap_error_label"),
      "required-label": t("cap_required_label"),
      "troubleshooting-label": t("cap_troubleshooting_label"),
      "group-aria-label": t("cap_group_aria_label"),
      "verify-aria-label": t("cap_verify_aria_label"),
      "verifying-aria-label": t("cap_verifying_aria_label"),
      "verified-aria-label": t("cap_verified_aria_label"),
      "error-aria-label": t("cap_error_aria_label"),
    };
    for (const [attr, value] of Object.entries(labels)) {
      el.setAttribute(`data-cap-i18n-${attr}`, value);
    }
  }

  function mountWidget() {
    if (widget) widget.remove();
    solving = false;
    widget = document.createElement("cap-widget");
    widget.setAttribute("data-cap-api-endpoint", `/cap/${pageToken}/`);
    applyWidgetAttrs(widget);
    widget.addEventListener("solve", (event) => {
      solving = false;
      submit(event.detail.token);
    });
    widget.addEventListener("error", async (event) => {
      if (finished) return;
      solving = false;
      clearTimeout(stallTimer);
      errors += 1;
      const detail = (event && event.detail && (event.detail.message || event.detail.code)) || "";
      console.warn("cap error", detail);
      // The proxy refuses work for sessions that already ended; say so instead of looping.
      if (await checkState()) return;
      setStatus(() => t("status_cap_error"), "bad");
      actions.hidden = false;
      reviewBtn.hidden = errors < 2;
    });
    // Re-armed on every progress event: only a solve that started and then went quiet counts as stalled.
    widget.addEventListener("progress", () => {
      solving = true;
      armStallWatch();
    });
    clearTimeout(stallTimer);
    slot.appendChild(widget);
  }

  function armStallWatch() {
    clearTimeout(stallTimer);
    stallTimer = setTimeout(() => {
      if (finished || submitting) return;
      solving = false;
      setStatus(() => t("status_stalled"), "bad");
      actions.hidden = false;
      retryBtn.hidden = false;
      reviewBtn.hidden = false;
    }, STALL_MS);
  }

  async function checkState() {
    try {
      const data = await post("/api/state", { pt: pageToken });
      if (data.status === "review") {
        finish(() => t("status_review"), "", 0);
        return true;
      }
      return false;
    } catch (err) {
      if (err.status === 410 || err.status === 403) {
        finish(errRenderer(err), "bad", 0);
        return true;
      }
      return false;
    }
  }

  async function submit(token) {
    if (finished || submitting) return;
    submitting = true;
    clearTimeout(stallTimer);
    setStatus(() => t("status_submitting"));
    try {
      const data = await post("/api/complete", { pt: pageToken, token });
      if (finished) return;
      if (data.status === "passed") {
        haptic("success");
        finish(() => t("status_passed"), "ok", 2500);
      } else if (data.status === "review") {
        finish(() => data.message || t("status_review"), "", 0);
      } else if (data.status === "failed") {
        haptic("error");
        finish(() => data.message || t("status_failed"), "bad", 0);
      } else {
        errors += 1;
        setStatus(() => data.message || t("status_retry"), "bad");
        actions.hidden = false;
        reviewBtn.hidden = errors < 2;
        mountWidget();
      }
    } catch (err) {
      if (finished) return;
      if (err.status === 410) {
        finish(errRenderer(err), "bad", 0);
        return;
      }
      errors += 1;
      setStatus(errRenderer(err), "bad");
      actions.hidden = false;
      reviewBtn.hidden = errors < 2;
    } finally {
      submitting = false;
    }
  }

  retryBtn.addEventListener("click", () => {
    setStatus(null);
    mountWidget();
  });

  reviewBtn.addEventListener("click", async () => {
    reviewBtn.disabled = true;
    try {
      const data = await post("/api/review", { pt: pageToken });
      finish(() => data.message || t("status_review_requested"), "", 0);
    } catch (err) {
      setStatus(errRenderer(err), "bad");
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
    sid = new URLSearchParams(location.search).get("sid");
    const savedLang = readSavedLang(sid);
    if (savedLang) currentLang = savedLang;
    if (tg) {
      try {
        tg.ready();
        tg.expand();
      } catch (_) {}
    }
    const catalogPromise = loadCatalog();
    if (!tg || !tg.initData) {
      catalog = await catalogPromise;
      setSubtitle(() => t("err_open_from_telegram"));
      setLanguage(savedLang || DEFAULT_LANG, false);
      return;
    }
    if (!sid) {
      catalog = await catalogPromise;
      setSubtitle(() => t("err_incomplete_link"));
      setLanguage(savedLang || DEFAULT_LANG, false);
      return;
    }
    try {
      const envPromise = collectEnv();
      catalog = await catalogPromise;
      if (savedLang) {
        setSubtitle(() => t("subtitle_preparing"));
        setLanguage(savedLang, false);
      }
      const env = await envPromise;
      const data = await post("/api/session", { sid, initData: tg.initData, env });
      pageToken = data.pt;
      const resolvedLang = currentLang || normalizeLang(data.lang) || DEFAULT_LANG;
      const userName = data.userName || "";
      const chatTitle = data.chatTitle || "";
      setSubtitle(() => {
        const group = chatTitle || t("default_group_name");
        return userName
          ? t("subtitle_named", { user: userName, group })
          : t("subtitle_anon", { group });
      });
      setLanguage(resolvedLang, false);
      if (data.status === "review") {
        finish(() => t("status_review"), "", 0);
        return;
      }
      startTimer(data.expiresIn || 0);
      if (!customElements.get("cap-widget")) {
        setStatus(() => t("status_widget_load_failed"), "bad");
        actions.hidden = false;
        retryBtn.hidden = true;
        reviewBtn.hidden = false;
        return;
      }
      mountWidget();
    } catch (err) {
      if (!catalog) catalog = await catalogPromise;
      setSubtitle(errRenderer(err));
      setLanguage(currentLang || savedLang || DEFAULT_LANG, false);
    }
  }

  init();
})();
