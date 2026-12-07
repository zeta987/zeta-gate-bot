// Isolated-world content script: waits for the Cap widget and clicks its trigger.
(function poll(n) {
  const w = document.querySelector("cap-widget");
  const t = w && w.shadowRoot && w.shadowRoot.querySelector(".captcha-trigger");
  if (t && !t.hasAttribute("disabled")) {
    setTimeout(() => t.click(), 600 + Math.random() * 900);
    return;
  }
  if (n < 120) setTimeout(() => poll(n + 1), 250);
})(0);
