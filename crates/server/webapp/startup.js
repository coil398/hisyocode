const appearance = (() => {
  const defaults = { theme: "system", textSize: "standard", shiftEnter: false };
  const key = "hisyocode-web-settings";
  let prefs;
  function read() {
    try { return { ...defaults, ...JSON.parse(localStorage.getItem(key)) }; }
    catch { return { ...defaults }; }
  }
  function apply() {
    const theme = ["light", "dark"].includes(prefs.theme) ? prefs.theme : null;
    const root = document.documentElement;
    if (theme) root.dataset.theme = theme;
    else delete root.dataset.theme;
    root.dataset.textSize = prefs.textSize;
    document.querySelector('meta[name="color-scheme"]').content = theme || "light dark";
    for (const tag of document.querySelectorAll('meta[name="theme-color"]')) {
      tag.dataset.systemMedia ||= tag.media;
      tag.media = !theme ? tag.dataset.systemMedia :
        tag.dataset.systemMedia.includes(theme) ? "all" : "not all";
    }
  }
  prefs = read();
  apply();
  window.addEventListener("storage", event => {
    if (event.key === key || event.key === null) { prefs = read(); apply(); }
  });
  return {
    get: id => prefs[id],
    set(id, value) {
      prefs[id] = value;
      apply();
      localStorage.setItem(key, JSON.stringify(prefs));
    },
  };
})();

window.addEventListener("DOMContentLoaded", () => {
  const notice = document.getElementById("error");
  const progress = document.getElementById("startup-progress");
  const pairing = document.getElementById("pair");
  const submit = document.getElementById("pair-submit");

  notice.hidden = true;
  notice.textContent = "";
  pairing.hidden = true;
  progress.hidden = false;

  import("./app.js").then(async app => {
    await app.start();
    submit.disabled = false;
  }).catch(error => {
    console.error(error);
    notice.textContent = "ウェブアプリを読み込めません。再読み込みしてください。";
    notice.hidden = false;
    progress.hidden = true;
    document.getElementById("connection").hidden = true;
    pairing.hidden = false;
  });
}, { once: true });
