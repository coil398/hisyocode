(() => {
  const schemeMeta = document.querySelector('meta[name="color-scheme"]');
  const systemDark = window.matchMedia("(prefers-color-scheme: dark)");
  const validPresets = new Set(["default", "claude", "codex", "antigravity", "grok"]);

  function getRenderedScheme() {
    const val = schemeMeta?.content;
    if (val === "light" || val === "dark") return val;
    return systemDark.matches ? "dark" : "light";
  }

  function toggleColorScheme() {
    if (!schemeMeta) return;
    const target = getRenderedScheme() === "dark" ? "light" : "dark";
    const systemScheme = systemDark.matches ? "dark" : "light";
    try {
      if (target === systemScheme) {
        localStorage.removeItem("color-scheme");
        schemeMeta.content = "light dark";
      } else {
        localStorage.setItem("color-scheme", target);
        schemeMeta.content = target;
      }
    } catch {
      schemeMeta.content = target === systemScheme ? "light dark" : target;
    }
  }

  function applyPreset(preset, persist = true) {
    const next = validPresets.has(preset) ? preset : "default";
    if (next === "default") {
      delete document.documentElement.dataset.preset;
    } else {
      document.documentElement.dataset.preset = next;
    }
    if (persist) {
      try {
        if (next === "default") {
          localStorage.removeItem("hisyocode-preset");
        } else {
          localStorage.setItem("hisyocode-preset", next);
        }
      } catch {}
    }
    for (const btn of document.querySelectorAll("[data-set-preset]")) {
      btn.setAttribute("aria-pressed", String(btn.dataset.setPreset === next));
    }
  }

  // Initialize preset button state from early head script
  applyPreset(document.documentElement.dataset.preset || "default", false);

  document.getElementById("theme-toggle")?.addEventListener("click", toggleColorScheme);
  for (const btn of document.querySelectorAll("[data-toggle-theme]")) {
    btn.addEventListener("click", toggleColorScheme);
  }
  for (const btn of document.querySelectorAll("[data-set-preset]")) {
    btn.addEventListener("click", () => applyPreset(btn.dataset.setPreset));
  }

  window.addEventListener("storage", (e) => {
    if (e.key === "color-scheme" && schemeMeta) {
      schemeMeta.content = (e.newValue === "light" || e.newValue === "dark") ? e.newValue : "light dark";
    } else if (e.key === "hisyocode-preset") {
      applyPreset(e.newValue || "default", false);
    }
  });

  // Generic accessible tablist controller (with hidden="until-found" & beforematch sync)
  function initTablist(tablist, onSelect) {
    if (!tablist) return null;
    const tabs = Array.from(tablist.querySelectorAll('[role="tab"]'));
    if (!tabs.length) return null;

    const panels = new Map();
    for (const tab of tabs) {
      const panel = document.querySelector(`[role="tabpanel"][aria-labelledby="${CSS.escape(tab.id)}"]`);
      if (panel) {
        panels.set(tab, panel);
        panel.addEventListener("beforematch", () => activate(tab, false));
      }
    }

    function activate(target, moveFocus = false) {
      for (const tab of tabs) {
        const selected = tab === target;
        tab.setAttribute("aria-selected", String(selected));
        tab.tabIndex = selected ? 0 : -1;
        tab.toggleAttribute("focusgroupstart", selected);
        const panel = panels.get(tab);
        if (panel) {
          if (selected) {
            panel.removeAttribute("hidden");
            panel.tabIndex = 0;
          } else {
            panel.setAttribute("hidden", "until-found");
            panel.removeAttribute("tabindex");
          }
        }
      }
      if (moveFocus) target.focus();
      onSelect?.(target);
    }

    for (const tab of tabs) {
      tab.addEventListener("click", () => activate(tab, false));
      tab.addEventListener("keydown", (e) => {
        const idx = tabs.indexOf(tab);
        let nextIdx = -1;
        if (e.key === "ArrowRight" || e.key === "ArrowDown") nextIdx = (idx + 1) % tabs.length;
        else if (e.key === "ArrowLeft" || e.key === "ArrowUp") nextIdx = (idx - 1 + tabs.length) % tabs.length;
        else if (e.key === "Home") nextIdx = 0;
        else if (e.key === "End") nextIdx = tabs.length - 1;
        if (nextIdx >= 0) {
          e.preventDefault();
          activate(tabs[nextIdx], true);
        }
      });
    }

    return { activate, tabs };
  }

  // Stage thread switching
  const threadMetaMap = {
    auth: {
      title: "API 認証の整理",
      meta: "Claude · この PC · hisyocode · main · 32%",
      model: "Claude · Opus 4.6",
      icon: "providers/claude-color.svg",
    },
    tests: {
      title: "並列テストの高速化",
      meta: "Codex · この PC · hisyocode · main · 48%",
      model: "Codex · GPT-6.2-Sol",
      icon: "providers/codex-color.svg",
    },
    wsl: {
      title: "WSL パス解決の修正",
      meta: "Antigravity · WSL2 Ubuntu · hisyocode · main · 19%",
      model: "Antigravity · Gemini 3.1",
      icon: "providers/antigravity-color.svg",
    },
  };

  initTablist(document.querySelector(".app-stage .thread-list"), (tab) => {
    const info = threadMetaMap[tab.dataset.thread];
    if (!info) return;
    const titleEl = document.getElementById("stage-thread-title");
    const metaEl = document.getElementById("stage-thread-meta");
    const chipEl = document.getElementById("stage-model-chip");
    if (titleEl) titleEl.textContent = info.title;
    if (metaEl) metaEl.textContent = info.meta;
    if (chipEl) {
      const img = chipEl.querySelector("img");
      const label = chipEl.querySelector("span");
      if (img) img.src = info.icon;
      if (label) label.textContent = info.model;
    }
  });

  // Stage right panel tabs
  initTablist(document.querySelector(".app-stage .right-tablist"));

  // Stage embedded terminal drawer
  const termToggle = document.getElementById("stage-term-toggle");
  const termDrawer = document.getElementById("stage-terminal");
  if (termToggle && termDrawer) {
    termToggle.addEventListener("click", () => {
      const open = termToggle.getAttribute("aria-expanded") === "true";
      termToggle.setAttribute("aria-expanded", String(!open));
      termDrawer.hidden = open;
    });
  }

  // Stage interactive approval card
  const apprActions = document.getElementById("demo-approval-actions");
  const apprDone = document.getElementById("demo-approval-done");
  const apprStatus = document.getElementById("demo-approval-status");
  const apprResult = document.getElementById("demo-approval-result");
  const apprReset = document.getElementById("demo-approval-reset");
  const authBadge = document.getElementById("thread-auth-badge");
  const authState = document.getElementById("thread-auth-state");

  if (apprActions && apprDone && apprStatus && apprResult && apprReset) {
    apprActions.addEventListener("click", (e) => {
      const btn = e.target.closest("[data-approve]");
      if (!btn) return;
      const mode = btn.dataset.approve;
      apprActions.hidden = true;
      apprDone.hidden = false;
      apprStatus.classList.remove("approval-note--ok", "approval-note--deny");

      if (mode === "deny") {
        apprStatus.textContent = "拒否しました";
        apprStatus.classList.add("approval-note--deny");
        apprResult.textContent = "コマンドの実行を拒否し、次の指示を待っています。";
      } else {
        apprStatus.textContent = mode === "session" ? "このセッションで許可" : "今回のみ許可";
        apprStatus.classList.add("approval-note--ok");
        apprResult.textContent = "許可してコマンドを実行しました（変更 1 ファイル確認）。";
        if (authBadge && authState) {
          authBadge.classList.remove("state-badge--warn");
          authBadge.classList.add("state-badge--run");
          authState.textContent = "実行中";
        }
      }
    });

    apprReset.addEventListener("click", () => {
      apprActions.hidden = false;
      apprDone.hidden = true;
      apprStatus.classList.remove("approval-note--ok", "approval-note--deny");
      apprStatus.textContent = "実行前の確認待ち";
      if (authBadge && authState) {
        authBadge.classList.remove("state-badge--run");
        authBadge.classList.add("state-badge--warn");
        authState.textContent = "要対応";
      }
    });
  }

  // Chapter 1: Model & Effort & Permission interactive picker
  const pickerCatalog = {
    claude: {
      models: [
        { name: "Claude Opus 4.6", tag: "既定 · Ctrl+1", default: true },
        { name: "Claude Sonnet 4.6", tag: "Ctrl+2", default: false },
        { name: "Claude Haiku 4.5", tag: "Ctrl+3", default: false },
      ],
      efforts: [
        { name: "low", default: false },
        { name: "medium", default: false },
        { name: "high", default: true },
      ],
    },
    codex: {
      models: [
        { name: "GPT-6.2-Sol", tag: "既定 · Ctrl+1", default: true },
        { name: "GPT-6.2-Astra", tag: "Ctrl+2", default: false },
      ],
      efforts: [
        { name: "low", default: false },
        { name: "medium", default: false },
        { name: "high", default: true },
        { name: "xhigh", default: false },
      ],
    },
    antigravity: {
      models: [
        { name: "Gemini 3.1 Pro", tag: "既定 · Ctrl+1", default: true },
        { name: "Claude Opus 4.6", tag: "Ctrl+2", default: false },
        { name: "GPT-OSS 120B", tag: "Ctrl+3", default: false },
      ],
      efforts: [
        { name: "low", default: false },
        { name: "high", default: true },
      ],
    },
  };

  const modelsListEl = document.getElementById("picker-models-list");
  const effortsListEl = document.getElementById("picker-efforts-list");

  function renderPicker(provider) {
    const data = pickerCatalog[provider];
    if (!data || !modelsListEl || !effortsListEl) return;

    modelsListEl.replaceChildren(
      ...data.models.map((m) => {
        const li = document.createElement("li");
        if (m.default) li.className = "is-default";
        const nameSpan = document.createElement("span");
        nameSpan.textContent = m.name;
        const tagSpan = document.createElement("span");
        tagSpan.textContent = m.tag;
        li.append(nameSpan, tagSpan);
        return li;
      })
    );

    effortsListEl.replaceChildren(
      ...data.efforts.map((ef) => {
        const li = document.createElement("li");
        if (ef.default) li.className = "is-default";
        const nameSpan = document.createElement("span");
        nameSpan.textContent = ef.name;
        li.append(nameSpan);
        if (ef.default) {
          const defSpan = document.createElement("span");
          defSpan.textContent = "既定";
          li.append(defSpan);
        }
        return li;
      })
    );
  }

  for (const btn of document.querySelectorAll("[data-pick-provider]")) {
    btn.addEventListener("click", () => {
      const prov = btn.dataset.pickProvider;
      for (const b of document.querySelectorAll("[data-pick-provider]")) {
        b.setAttribute("aria-pressed", String(b === btn));
      }
      renderPicker(prov);
    });
  }

  for (const listEl of [modelsListEl, effortsListEl]) {
    listEl?.addEventListener("click", (e) => {
      const li = e.target.closest("li");
      if (!li || !listEl.contains(li)) return;
      for (const item of listEl.children) {
        item.classList.toggle("is-default", item === li);
      }
    });
  }

  const permDescMap = {
    ask: "すべての編集とコマンドを実行前に確認します。",
    edit: "ファイルの読み取りと編集だけを自動許可し、コマンドは確認します。",
    auto: "編集と安全なコマンドを自動許可し、大きな影響がある操作だけ確認します。",
    bypass: "確認なしで自動で許可します。",
  };

  const permDescEl = document.getElementById("picker-perm-desc");
  for (const btn of document.querySelectorAll("[data-pick-perm]")) {
    btn.addEventListener("click", () => {
      const key = btn.dataset.pickPerm;
      for (const b of document.querySelectorAll("[data-pick-perm]")) {
        b.setAttribute("aria-pressed", String(b === btn));
      }
      if (permDescEl && permDescMap[key]) {
        permDescEl.textContent = permDescMap[key];
      }
    });
  }

  // Download OS tablist + sync with OS detection & jump links
  const osTabCtrl = initTablist(document.querySelector("#download .os-tablist"));

  function selectOsTab(os) {
    if (!osTabCtrl) return;
    const target = osTabCtrl.tabs.find((t) => t.dataset.osTab === os);
    if (target) osTabCtrl.activate(target, false);
  }

  if (document.documentElement.dataset.detectedOs) {
    selectOsTab(document.documentElement.dataset.detectedOs);
  }
  document.addEventListener("hisyocode:os-detected", (e) => {
    if (e.detail?.os) selectOsTab(e.detail.os);
  });

  document.addEventListener("click", (e) => {
    const jump = e.target.closest("[data-jump-os]");
    if (jump) selectOsTab(jump.dataset.jumpOs);
  });

  // Command copy buttons
  for (const btn of document.querySelectorAll("[data-copy]")) {
    btn.addEventListener("click", async () => {
      const text = btn.dataset.copy || "";
      const label = btn.querySelector("span");
      if (!text || !label) return;
      const orig = label.textContent;
      try {
        await navigator.clipboard.writeText(text);
        label.textContent = "コピーしました";
      } catch {
        label.textContent = "コピー失敗";
      }
      window.setTimeout(() => {
        label.textContent = orig;
      }, 1800);
    });
  }
})();
