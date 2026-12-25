const $ = id => document.getElementById(id);

export function installSettings({ rpc, element, button, icon, setText, error, connected, canPush, loadPush, togglePush, disconnect, activeProject }) {
  const dialog = $("settings");
  const content = $("settings-content");
  const query = $("settings-search");
  const nav = $("settings-categories");
  const underline = element("span", null, "tab-underline");
  underline.setAttribute("aria-hidden", "true");
  let tabs;
  new ResizeObserver(positionUnderline).observe(nav);
  let page = "general";
  let project = "";
  let snapshot;
  let session = 0;
  let busy = false;
  let edits = 0;
  let loadedPush = false;
  let pushEnabled = false;
  let pushProblem;
  let notificationStatus;
  const notificationKinds = [
    ["completed", "完了の通知"], ["failed", "失敗の通知"], ["waitingApproval", "承認待ちの通知"],
  ];
  let timer;
  let displayed;
  let failedRead = false;

  function deviceCategories() {
    const select = (id, name, choices) => ({
      id, name, kind: "segment", value: appearance.get(id),
      choices: choices.map(([value, label]) => ({ value, label })),
    });
    return [
      { id: "device", name: "この端末", groups: [
        { name: "表示", rows: [
          select("theme", "テーマ", [["system", "OS に合わせる"], ["dark", "ダーク"], ["light", "ライト"]]),
          select("textSize", "文字の大きさ", [["small", "小さめ"], ["standard", "標準"], ["large", "大きめ"]]),
        ] },
        { name: "動き", rows: [
          ...(matchMedia("(hover: none) and (pointer: coarse)").matches ? [] : [
            { id: "shiftEnter", name: "Shift+Enter で送信", kind: "toggle", value: appearance.get("shiftEnter") },
          ]),
        ] },
        { name: "通知", rows: [
          ...(canPush ? [
            { id: "notifications", name: "通知", description: pushProblem?.message || "", kind: "toggle", value: pushEnabled && (notificationStatus?.registered ?? true), disabled: !loadedPush },
          ] : [{ id: "notification-registration", name: "通知", kind: "value",
            value: notificationStatus?.registered ? "登録あり" : "登録なし" }]),
          ...notificationKinds.map(([kind, name]) => ({
            id: `notification-${kind}`, name, kind: "toggle", notification: kind,
            value: notificationStatus?.filters[kind] ?? false, disabled: !notificationStatus,
          })),
        ] },
      ] },
      { id: "connection", name: "接続", groups: [
        { name: "この PC", rows: [
          { id: "computer", name: "PC 名", kind: "value", value: snapshot?.computerName || "" },
          { id: "address", name: "接続先アドレス", kind: "value", value: location.host },
        ] },
        { name: "スマホ", rows: [
          { id: "disconnect", name: "この端末を外す", kind: "action", action: "外す" },
        ] },
        { name: "hisyocode", rows: [
          { id: "version", name: "バージョン", kind: "value", value: snapshot?.version || "" },
        ] },
      ] },
    ];
  }

  function confirmAction(title, action) {
    const prompt = $("settings-confirm");
    $("settings-confirm-title").textContent = title;
    $("settings-confirm-action").textContent = action;
    prompt.returnValue = "";
    prompt.showModal();
    return new Promise(resolve => {
      prompt.addEventListener("close", () => resolve(prompt.returnValue === "confirm"), { once: true });
    });
  }

  function report(problem) {
    error(problem, "settings-error");
  }

  async function save(row, value) {
    if (busy) return;
    busy = true;
    edits += 1;
    const focused = document.activeElement?.id;
    content.inert = true;
    $("settings-categories").inert = true;
    query.disabled = true;
    const current = session;
    report(null);
    const local = !row.storage;
    try {
      if (row.id === "disconnect") {
        if (await confirmAction("この端末を外しますか？", "外す")) {
          await rpc("phone.revoke");
          disconnect();
        }
      } else if (row.id === "notifications") {
        pushEnabled = await togglePush(value);
        notificationStatus = await rpc("phone.notifications");
      } else if (row.notification) {
        const updated = await rpc("phone.setNotification", { kind: row.notification, enabled: value });
        if (current === session) notificationStatus = updated;
      } else if (local) {
        appearance.set(row.id, value);
      } else {
        if (row.kind === "action" && !await confirmAction("フォルダの設定を戻しますか？", "戻す")) return;
        const updated = await rpc("phone.setSetting", { id: row.id, value, project: project || null });
        if (current === session) snapshot = updated;
      }
    } catch (problem) {
      if (current === session) report(problem);
    } finally {
      busy = false;
      content.inert = false;
      $("settings-categories").inert = false;
      query.disabled = false;
      if (current === session) {
        // Preserve a text draft on a failed save so it can be corrected.
        if (!$("settings-error").hidden && content.querySelector("form[data-dirty]")) {
          content.querySelector("form[data-dirty] button").disabled = false;
        } else {
          displayed = undefined;
          render();
        }
        if (focused) document.getElementById(focused)?.focus({ preventScroll: true });
      } else if (dialog.open) {
        refresh();
      }
    }
  }

  // A row keeps its controls when only its value changed, so a switch finishes its animation.
  function rowElement(row, drawn) {
    const { value, ...fixed } = row;
    const reusable = ["toggle", "value"].includes(row.kind);
    const source = JSON.stringify(reusable ? fixed : row);
    const existing = reusable && drawn.get(row.id);
    if (existing && existing.dataset.source === source) {
      const input = document.getElementById("setting-" + row.id);
      if (row.kind === "toggle") input.checked = value;
      if (row.kind === "value") setText(input, value);
      return existing;
    }
    const box = element("div", null, "settings-row");
    box.dataset.source = source;
    box.dataset.setting = row.id;
    const id = "setting-" + row.id;
    const title = element("label", row.name);
    if (row.kind === "segment") title.id = id + "-label";
    else title.htmlFor = id;
    const label = element("div");
    label.append(title);
    const description = row.description || row.choices?.find(choice => choice.value === row.value)?.description;
    if (description) {
      const hint = element("p", description, "settings-description");
      hint.id = id + "-description";
      label.append(hint);
    }
    box.append(label);
    let input;
    if (row.kind === "select") {
      input = element("select");
      input.append(...row.choices.map(choice => new Option(choice.label, choice.value)));
      input.value = row.value;
      input.addEventListener("change", () => save(row, input.value));
    } else if (row.kind === "segment") {
      input = element("div", null, "segment");
      input.setAttribute("role", "radiogroup");
      input.setAttribute("aria-labelledby", id + "-label");
      input.append(...row.choices.map(choice => {
        const option = button(choice.label, () => { if (choice.value !== row.value) save(row, choice.value); });
        option.id = `${id}-${choice.value}`;
        option.setAttribute("role", "radio");
        option.setAttribute("aria-checked", String(choice.value === row.value));
        return option;
      }));
    } else if (row.kind === "toggle") {
      input = element("input");
      input.type = "checkbox";
      input.setAttribute("role", "switch");
      input.checked = value;
      input.addEventListener("change", () => save(row, input.checked));
    } else if (row.kind === "action") {
      input = button(row.action || "戻す", () => save(row, null));
    } else if (row.kind === "value") {
      input = element("output", value);
    } else {
      const form = element("form");
      input = element(row.kind === "textarea" ? "textarea" : "input");
      input.value = row.value;
      input.name = row.id;
      if (row.kind === "percent") {
        input.type = "number";
        input.min = 1;
        input.max = 100;
        input.required = true;
      }
      const submit = element("button", "保存", "primary");
      submit.type = "submit";
      submit.disabled = true;
      input.addEventListener("input", () => {
        submit.disabled = String(row.value) === input.value;
        form.toggleAttribute("data-dirty", !submit.disabled);
      });
      form.addEventListener("submit", event => {
        event.preventDefault();
        submit.disabled = true;
        save(row, row.kind === "percent" ? input.valueAsNumber : input.value);
      });
      form.append(input, submit);
      box.append(form);
    }
    if (row.kind !== "segment") input.id = id;
    if (description) input.setAttribute("aria-describedby", id + "-description");
    if (row.disabled) input.disabled = true;
    if (!input.parentNode) {
      if (row.kind === "toggle") {
        const hit = element("label", null, "settings-switch");
        hit.append(input);
        box.append(hit);
      } else if (row.kind === "select") {
        // The row label names the select. A label here would add the chosen value to that name.
        const control = element("span", null, "pick");
        control.append(element("span", input.selectedOptions[0]?.text, "pick-value"), icon("chevron-down"), input);
        box.append(control);
      } else box.append(input);
    }
    return box;
  }

  function selectPage(id, row) {
    page = id;
    query.value = "";
    render();
    content.scrollTop = 0;
    const tab = nav.querySelector("[aria-current=true]");
    if (tab) {
      const padding = parseFloat(getComputedStyle(nav).paddingInlineStart);
      const start = tab.offsetLeft - padding;
      const end = tab.offsetLeft + tab.offsetWidth + padding - nav.clientWidth;
      nav.scrollLeft = Math.min(start, Math.max(end, nav.scrollLeft));
    }
    const focus = row ? document.getElementById("setting-" + row) : tab;
    if (row) focus?.scrollIntoView({ block: "nearest" });
    focus?.focus({ preventScroll: true });
  }

  function positionUnderline() {
    if (!dialog.open || nav.hidden) return;
    const tab = nav.querySelector("[aria-current=true]");
    underline.hidden = !tab;
    if (tab) {
      underline.style.setProperty("--tab-start", `${tab.offsetLeft}px`);
      underline.style.setProperty("--tab-width", `${tab.offsetWidth}px`);
    }
  }

  function projectPicker(projects) {
    const select = element("select");
    select.setAttribute("aria-label", "フォルダ");
    select.replaceChildren(new Option("フォルダを選ぶ", ""), ...projects.map(row => new Option(row.name, row.id)));
    select.value = project;
    select.addEventListener("change", () => {
      project = select.value;
      snapshot = { ...snapshot, categories: [] };
      displayed = undefined;
      refresh();
    });
    const section = element("div", null, "settings-project");
    const control = element("span", null, "select-control");
    control.append(select, icon("chevron-down"));
    section.append(control);
    const path = projects.find(row => row.id === project)?.path;
    if (path && page === "project") section.append(element("p", path, "settings-description"));
    return section;
  }

  function render() {
    const categories = [...(snapshot?.categories || []), ...deviceCategories()];
    const search = query.value.trim().toLowerCase();
    const category = categories.find(row => row.id === page);
    const matchProject = page === "project" || page === "general";
    const drawn = new Map(Array.from(content.querySelectorAll(".settings-row"), row => [row.dataset.setting, row]));
    const labels = JSON.stringify(categories.map(({ id, name }) => [id, name]));
    const data = JSON.stringify([labels, category, search,
      search && categories, page, matchProject && [project, snapshot?.projects]]);
    if (data === displayed) return;
    displayed = data;
    const focused = document.activeElement?.id;
    nav.hidden = Boolean(search);
    if (labels !== tabs) {
      tabs = labels;
      nav.replaceChildren(...categories.map(category => {
        const tab = button(category.name, () => selectPage(category.id), "quiet");
        tab.dataset.category = category.id;
        return tab;
      }), underline);
    }
    for (const tab of nav.querySelectorAll("button")) {
      tab.setAttribute("aria-current", String(page === tab.dataset.category));
    }
    positionUnderline();
    if (search) {
      const results = element("div", null, "settings-results rows");
      for (const category of categories) for (const group of category.groups) for (const row of group.rows) {
        if (![row.name, row.description, group.name, category.name].some(text => text?.toLowerCase().includes(search))) continue;
        const result = button(null, () => selectPage(category.id, row.id), "row");
        result.append(element("span", row.name), element("span", category.name, "row-value"), icon("chevron-right"));
        results.append(result);
      }
      content.replaceChildren(results);
    } else {
      const view = element("div", null, "settings-page");
      view.toggleAttribute("data-enter", dialog.dataset.page !== page);
      if (!snapshot && page === "general") {
        const loading = element("p", null, "settings-loading");
        const spinner = element("span", null, "spinner");
        spinner.setAttribute("aria-hidden", "true");
        loading.append(spinner, element("span", "設定を読み込み中"));
        loading.setAttribute("role", "status");
        view.append(loading);
      }
      if (matchProject && snapshot?.projects?.length && (page === "project" || project)) {
        view.append(projectPicker(snapshot.projects));
      }
      if (category) {
        for (const group of category.groups) {
          if (!group.rows.length) continue;
          const section = element("section", null, "settings-group");
          if (group.name) section.append(element("h3", group.name));
          const rows = element("div", null, "settings-rows rows");
          rows.append(...group.rows.map(row => rowElement(row, drawn)));
          section.append(rows);
          view.append(section);
        }
      }
      content.replaceChildren(view);
    }
    if (focused?.startsWith("setting-")) {
      document.getElementById(focused)?.focus({ preventScroll: true });
    }
    dialog.dataset.page = page;
  }

  let reading;
  async function refresh() {
    clearTimeout(timer);
    if (!dialog.open || document.hidden) return;
    const current = session;
    if (reading === current) return;
    const selected = project;
    const edit = edits;
    reading = current;
    try {
      if (!busy && !content.querySelector("form[data-dirty]")) {
        // The PC has one waiting slot shared with the live conversation.
        const updated = await rpc("phone.settings", { project: selected || null });
        const notifications = await rpc("phone.notifications");
        if (current !== session || edit !== edits || busy || content.querySelector("form[data-dirty]")) return;
        if (selected !== project) {
          return;
        }
        snapshot = updated;
        notificationStatus = notifications;
        project = updated.project || "";
        if (failedRead) report(null);
        failedRead = false;
        render();
      }
    } catch (problem) {
      if (current === session) {
        failedRead = true;
        report(problem);
      }
    } finally {
      if (reading === current) reading = undefined;
      if (dialog.open && current === session) timer = setTimeout(refresh, 750);
    }
  }

  function sync() {
    if (history.state?.settings && connected()) {
      if (dialog.open) return;
      session += 1;
      const current = session;
      project = activeProject() || "";
      page = "general";
      query.value = "";
      displayed = undefined;
      loadedPush = false;
      pushProblem = null;
      notificationStatus = null;
      failedRead = false;
      report(null);
      dialog.showModal();
      if (document.documentElement.hasAttribute("data-keyboard-nav")) $("settings-back").focus({ preventScroll: true });
      render();
      content.scrollTop = 0;
      refresh();
      if (canPush) loadPush().then(enabled => {
        if (current !== session) return;
        loadedPush = true;
        pushEnabled = enabled;
        render();
      }).catch(problem => {
        if (current === session) {
          pushProblem = problem;
          render();
        }
      });
    } else if (dialog.open) {
      dialog.close();
    }
  }

  $("settings-back").addEventListener("click", () => history.back());
  dialog.addEventListener("close", () => {
    session += 1;
    clearTimeout(timer);
    snapshot = null;
    if (history.state?.settings) history.back();
  });
  query.addEventListener("input", () => { render(); content.scrollTop = 0; });
  query.addEventListener("keydown", event => {
    if (event.key === "Enter") content.querySelector(".settings-results button")?.click();
  });
  window.addEventListener("storage", () => { if (dialog.open) render(); });
  document.addEventListener("visibilitychange", refresh);
  return sync;
}
