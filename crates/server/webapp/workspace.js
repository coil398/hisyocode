import { copyText } from "./markdown.js";

const keys = [
  ["Tab", "\t"], ["Esc", "\x1b"], ["Ctrl+C", "\x03"], ["Ctrl+D", "\x04"],
  ["↑", "\x1b[A"], ["↓", "\x1b[B"], ["←", "\x1b[D"], ["→", "\x1b[C"],
];

export function installWorkspace({ rpc, element, button, icon, state, handleError, startFromPull }) {
  const $ = id => document.getElementById(id);
  const dialog = $("workspace");
  const body = $("workspace-body");
  const tabs = $("workspace-tabs");
  const modes = [["files", "ファイル"], ["terminal", "ターミナル"], ["git", "変更"]];
  let mode = "files";
  let directory = "";
  let opened = null;
  let terminal = null;
  let place = null;

  const where = () => {
    const thread = state.detail?.thread;
    return thread?.cwd ? { cwd: thread.cwd, location: thread.location } : null;
  };

  function stopTerminal() {
    if (terminal) clearTimeout(terminal.timer);
    terminal = null;
  }

  function fail(error) {
    if (!dialog.open) return;
    if (error?.message === "接続が解除されました") handleError(error);
    $("workspace-error").textContent = error?.message || String(error);
    $("workspace-error").hidden = false;
  }

  function clearFailure() {
    $("workspace-error").hidden = true;
  }

  function drawTabs() {
    tabs.replaceChildren(...modes.map(([id, label]) => {
      const tab = button(label, () => select(id));
      tab.setAttribute("role", "tab");
      tab.setAttribute("aria-selected", String(id === mode));
      return tab;
    }));
  }

  async function select(next) {
    stopTerminal();
    mode = next;
    drawTabs();
    clearFailure();
    $("workspace-title").textContent = modes.find(([id]) => id === next)[1];
    $("workspace-actions").replaceChildren();
    body.replaceChildren(element("p", "読み込み中", "muted"));
    try {
      if (next === "files") await (opened ? showFile(opened) : listFiles(directory));
      else if (next === "terminal") await openTerminal();
      else await showGit();
    } catch (error) {
      fail(error);
    }
  }

  async function listFiles(path) {
    const result = await rpc("phone.files", { ...place, path });
    if (mode !== "files" || !dialog.open) return;
    directory = result.path === "." ? "" : result.path;
    opened = null;
    $("workspace-title").textContent = directory ? directory.split("/").at(-1) : "ファイル";
    $("workspace-actions").replaceChildren();
    const rows = [];
    if (directory) {
      const parent = directory.split("/").slice(0, -1).join("/");
      rows.push(entryRow("..", true, () => listFiles(parent).catch(fail)));
    }
    for (const entry of result.entries) {
      rows.push(entryRow(entry.name, entry.directory, () => (entry.directory
        ? listFiles(entry.path) : showFile(entry.path)).catch(fail)));
    }
    const list = element("div", null, "workspace-list");
    list.append(...rows);
    body.replaceChildren(list);
    clearFailure();
  }

  function pathSpan(path) {
    const span = element("span", null, "diff-path");
    const parts = path.split("/");
    parts.forEach((part, index) => {
      span.append(part + (index < parts.length - 1 ? "/" : ""));
      if (index < parts.length - 1) span.append(document.createElement("wbr"));
    });
    return span;
  }

  function entryRow(name, folder, action) {
    const row = button(null, action, "workspace-row");
    row.append(icon(folder ? "folder" : "file"), element("span", name));
    if (folder) row.append(icon("chevron-right"));
    return row;
  }

  async function showFile(path) {
    const file = await rpc("phone.file", { ...place, path });
    if (mode !== "files" || !dialog.open) return;
    opened = path;
    $("workspace-title").textContent = file.name;
    const back = button("戻る", () => {
      opened = null;
      listFiles(directory).catch(fail);
    });
    const actions = [back];
    if (file.kind === "image") {
      const bytes = Uint8Array.from(atob(file.data), char => char.charCodeAt(0));
      const image = element("img", null, "workspace-image");
      image.src = URL.createObjectURL(new Blob([bytes], { type: file.mime }));
      image.alt = file.name;
      image.addEventListener("load", () => URL.revokeObjectURL(image.src), { once: true });
      body.replaceChildren(image);
    } else {
      const pre = element("pre", file.text, "workspace-text");
      pre.tabIndex = 0;
      body.replaceChildren(pre);
      actions.push(copyButton(() => file.text));
    }
    $("workspace-actions").replaceChildren(...actions);
    clearFailure();
  }

  function copyButton(text) {
    const control = button("コピー", async () => {
      try {
        control.textContent = await copyText(text()) ? "コピーしました" : "コピーできませんでした";
      } catch {
        control.textContent = "コピーできませんでした";
      }
    });
    return control;
  }

  async function openTerminal(restart = false) {
    const output = element("pre", null, "terminal-output");
    output.tabIndex = 0;
    output.setAttribute("aria-label", "ターミナルの出力");
    const input = element("input", null, "terminal-input");
    input.setAttribute("aria-label", "コマンド");
    input.autocapitalize = "off";
    input.autocomplete = "off";
    input.spellcheck = false;
    const send = (data, now = true) => poll(now ? { input: data } : {});
    const line = element("form", null, "terminal-line");
    line.append(input, button("送信", () => line.requestSubmit(), "primary"));
    line.addEventListener("submit", event => {
      event.preventDefault();
      const text = input.value;
      input.value = "";
      send(text + "\r");
    });
    const bar = element("div", null, "terminal-keys");
    bar.append(...keys.map(([label, data]) => button(label, () => send(data))));
    if (navigator.clipboard?.readText) {
      bar.append(button("貼り付け", async () => {
        try {
          const text = await navigator.clipboard.readText();
          if (text) send(text);
        } catch (error) {
          fail(new Error("貼り付けできませんでした"));
        }
      }));
    }
    $("workspace-actions").replaceChildren(
      copyButton(() => window.getSelection()?.toString() || output.textContent),
      button("開き直す", () => { stopTerminal(); openTerminal(true).catch(fail); }),
    );
    body.replaceChildren(output, line, bar);
    terminal = { output, version: null, timer: 0, busy: false, restart };
    const current = terminal;
    const cell = element("span", "M", "terminal-cell");
    output.append(cell);
    const width = cell.getBoundingClientRect().width || 8;
    cell.remove();
    current.cols = Math.max(20, Math.floor(output.clientWidth / width));
    current.rows = 24;

    async function poll(extra = {}) {
      if (terminal !== current || current.busy) {
        if (terminal === current && extra.input != null) current.pending = (current.pending || "") + extra.input;
        return;
      }
      current.busy = true;
      try {
        const input = extra.input ?? current.pending;
        current.pending = "";
        const result = await rpc("phone.terminal", {
          ...place, cols: current.cols, rows: current.rows, since: current.version ?? undefined,
          input, restart: current.restart || undefined,
        });
        current.restart = false;
        if (terminal !== current) return;
        clearFailure();
        if (result.text != null) {
          const follow = output.scrollHeight - output.clientHeight - output.scrollTop < 32;
          output.textContent = result.text;
          if (follow) output.scrollTop = output.scrollHeight;
        }
        current.version = result.version;
      } catch (error) {
        if (terminal === current) fail(error);
      } finally {
        current.busy = false;
        if (terminal === current) {
          clearTimeout(current.timer);
          current.timer = setTimeout(poll, current.pending ? 0 : 800);
        }
      }
    }
    await poll();
    input.focus({ preventScroll: true });
  }

  async function showGit() {
    const [status, pulls] = await Promise.all([
      rpc("phone.git", place),
      rpc("phone.prs", place).catch(() => ({ prs: [] })),
    ]);
    if (mode !== "git" || !dialog.open) return;
    const sections = [];
    if (!status.repository) {
      body.replaceChildren(element("p", "Git のフォルダではありません", "muted"));
      return;
    }
    if (status.branch) sections.push(element("h3", status.branch));
    if (status.pr) {
      const pr = status.pr;
      const link = element("a", `#${pr.number} ${pr.title}`, "workspace-row");
      link.href = pr.url;
      link.target = "_blank";
      link.rel = "noopener noreferrer";
      sections.push(link);
      const counts = ["passed", "pending", "failed"].map(name => [name, pr.checks.filter(check => check.state === name)]);
      const summary = [["passed", "成功"], ["pending", "実行中"], ["failed", "失敗"]]
        .map(([name, label]) => [label, counts.find(([key]) => key === name)[1].length])
        .filter(([, count]) => count).map(([label, count]) => `${label} ${count}`);
      if (summary.length) sections.push(element("p", summary.join(" · "), "muted"));
      for (const check of pr.checks.filter(check => check.state === "failed")) {
        sections.push(element("p", check.name, "status-error"));
      }
    }
    const files = element("div", null, "workspace-list");
    for (const file of status.files) {
      const row = element("div", null, "workspace-row workspace-change");
      const counts = element("span", null, "muted");
      if (!file.untracked) counts.append(element("span", "+" + file.added, "added"), " ", element("span", "−" + file.removed, "removed"));
      else counts.textContent = "新規";
      row.append(icon("file-diff"), pathSpan(file.path), counts);
      files.append(row);
    }
    if (status.files.length) sections.push(files);
    if (status.files.length) {
      const form = element("form", null, "form");
      const message = element("textarea");
      message.rows = 2;
      message.placeholder = "コミットメッセージ";
      message.setAttribute("aria-label", "コミットメッセージ");
      const actions = element("div", null, "settings-confirm-actions");
      const commit = push => async event => {
        event?.preventDefault?.();
        const text = message.value.trim();
        if (!text) return fail(new Error("コミットメッセージを入力してください"));
        for (const control of actions.children) control.disabled = true;
        try {
          await rpc("phone.commit", { ...place, message: text, push });
          await showGit();
        } catch (error) {
          await showGit().catch(() => {});
          fail(error);
          for (const control of actions.children) control.disabled = false;
        }
      };
      const submit = button("コミット", commit(false));
      const pushButton = button("コミットして push", commit(true), "primary");
      actions.append(submit, pushButton);
      form.append(message, actions);
      form.addEventListener("submit", commit(false));
      sections.push(form);
    }
    if (pulls.prs.length) {
      sections.push(element("h3", "オープンな PR"));
      const list = element("div", null, "workspace-list");
      for (const pr of pulls.prs) {
        const row = button(null, () => {
          dialog.close();
          startFromPull(place, pr);
        }, "workspace-row");
        row.append(element("span", `#${pr.number} ${pr.title}`));
        row.append(icon("chevron-right"));
        list.append(row);
      }
      sections.push(list);
    }
    body.replaceChildren(...sections);
    clearFailure();
  }

  function open(next = "files", path = null) {
    place = where();
    if (!place || dialog.open) return;
    mode = next;
    directory = "";
    opened = path;
    drawTabs();
    dialog.showModal();
    select(next);
  }

  function openFile(target) {
    const thread = state.detail?.thread;
    if (!thread?.cwd) return;
    let path = target.replace(/(?::\d+(?::\d+)?|#L\d+.*)$/, "").replaceAll("\\", "/");
    const root = thread.cwd.replaceAll("\\", "/").replace(/\/$/, "");
    if (path.startsWith(root + "/")) path = path.slice(root.length + 1);
    path = path.replace(/^\.\//, "");
    place = where();
    if (dialog.open) dialog.close();
    mode = "files";
    opened = path;
    directory = path.split("/").slice(0, -1).join("/");
    drawTabs();
    dialog.showModal();
    $("workspace-title").textContent = path.split("/").at(-1);
    body.replaceChildren(element("p", "読み込み中", "muted"));
    showFile(path).catch(error => {
      opened = null;
      fail(error);
      listFiles(directory).catch(() => {});
    });
  }

  dialog.addEventListener("close", stopTerminal);
  $("open-workspace").addEventListener("click", () => open());
  return { open, openFile };
}
