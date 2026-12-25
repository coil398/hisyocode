import { copyText } from "./markdown.js";
import { scrollX, syncScroll } from "./scroll.js";

const keys = [
  ["Tab", "\t"], ["Esc", "\x1b"], ["Ctrl+C", "\x03"], ["Ctrl+D", "\x04"],
  ["↑", "\x1b[A"], ["↓", "\x1b[B"], ["←", "\x1b[D"], ["→", "\x1b[C"],
];

export function installWorkspace({ rpc, element, button, chevron, icon, iconButton, state, handleError, errorMessage, startFromPull, insertReview }) {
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
  let route;
  let repository;
  let scope = "working";
  let reviewRequest = 0;
  let fileRequest = 0;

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
    errorMessage(error instanceof Error ? error : new Error(String(error)), "workspace-error");
  }

  function clearFailure() {
    errorMessage(null, "workspace-error");
  }

  function loading() {
    return element("p", "読み込み中", "loading muted shimmer");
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
    for (const id of ["workspace-back", "workspace-actions", "workspace-review-controls"]) $(id).replaceChildren();
    body.replaceChildren(loading());
    try {
      if (next === "files") await (opened ? showFile(opened) : listFiles(directory));
      else if (next === "terminal") await openTerminal();
      else await showGit();
    } catch (error) {
      fail(error);
    }
  }

  // Only the latest read may draw: the tab, the thread, or the folder can change while one is on its way.
  async function readFiles(method, path) {
    const request = ++fileRequest;
    const base = place;
    const current = () => request === fileRequest && mode === "files" && dialog.open && base === place;
    try {
      const result = await rpc(method, { ...base, path });
      return current() ? result : null;
    } catch (error) {
      if (current()) throw error;
      return null;
    }
  }

  async function listFiles(path) {
    const result = await readFiles("phone.files", path);
    if (!result) return;
    directory = result.path === "." ? "" : result.path;
    opened = null;
    $("workspace-title").textContent = directory ? directory.split("/").at(-1) : "ファイル";
    $("workspace-back").replaceChildren();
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
    const list = element("div", null, "rows");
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
    const row = button(null, action, "row");
    row.append(icon(folder ? "folder" : "file"), element("span", name));
    if (folder) row.append(icon("chevron-right"));
    return row;
  }

  async function showFile(path) {
    const file = await readFiles("phone.file", path);
    if (!file) return;
    opened = path;
    $("workspace-title").textContent = file.name;
    $("workspace-back").replaceChildren(iconButton("arrow-left", "戻る", () => {
      opened = null;
      listFiles(directory).catch(fail);
    }));
    $("workspace-actions").replaceChildren();
    if (file.kind === "image") {
      const bytes = Uint8Array.from(atob(file.data), char => char.charCodeAt(0));
      const image = element("img", null, "workspace-image");
      image.src = URL.createObjectURL(new Blob([bytes], { type: file.mime }));
      image.alt = file.name;
      image.addEventListener("load", () => URL.revokeObjectURL(image.src), { once: true });
      body.replaceChildren(image);
    } else {
      const pre = element("pre", null, "workspace-text");
      pre.append(element("code", file.text));
      body.replaceChildren(scrollX(pre, file.name));
      $("workspace-actions").append(copyButton(() => file.text));
    }
    clearFailure();
  }

  function copyButton(text) {
    const control = iconButton("copy", "コピー", async () => {
      let copied = false;
      try { copied = await copyText(text()); } catch { /* Reported below. */ }
      if (!copied) return fail(new Error("コピーできませんでした"));
      control.replaceChildren(icon("check"), element("span", "コピーしました", "sr-only"));
      setTimeout(() => control.replaceChildren(icon("copy")), 1500);
    });
    return control;
  }

  async function openTerminal(restart = false) {
    const output = element("pre", null, "terminal-output");
    const input = element("input", null, "terminal-input");
    input.setAttribute("aria-label", "コマンド");
    input.autocapitalize = "off";
    input.autocomplete = "off";
    input.spellcheck = false;
    const send = (data, now = true) => poll(now ? { input: data } : {});
    const line = element("form", null, "terminal-line");
    line.append(input, iconButton("arrow-up", "送信", () => line.requestSubmit(), "round-button"));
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
      iconButton("refresh-cw", "開き直す", () => { stopTerminal(); openTerminal(true).catch(fail); }),
    );
    body.replaceChildren(scrollX(output, "ターミナルの出力"), line, bar);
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
          syncScroll(output);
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

  function fileReview(file, query) {
    const details = element("details", null, "diff-file");
    const heading = element("summary");
    const counts = element("span", null, "diff-counts");
    if (file.added != null && file.removed != null) {
      counts.append(element("span", "+" + file.added, "added"), " ", element("span", "−" + file.removed, "removed"));
    }
    if (file.untracked) counts.append("新規");
    heading.append(icon("file-diff"), pathSpan(file.path), counts, chevron());
    details.append(heading);
    const content = element("div", null, "review-file");
    details.append(content);
    const quote = line => {
      const location = line?.new != null ? `:${line.new}` : line?.old != null ? `（変更前 ${line.old} 行）` : "";
      const excerpt = line ? `\n> ${line.mark}${line.text}` : "";
      dialog.close();
      insertReview(route, `${query.repository} / ${file.path}${location}${excerpt}\n\n`);
    };
    let reading = false;
    let loaded = false;
    details.addEventListener("toggle", async () => {
      if (!details.open || reading || loaded) return;
      reading = true;
      content.replaceChildren(loading());
      try {
        const result = await rpc("phone.gitFile", { ...query, fileId: file.id });
        if (!details.isConnected) return;
        const rows = element("div", null, "review-lines");
        for (const message of result.summary) rows.append(element("div", message, "review-hunk"));
        for (const hunk of result.hunks) {
          rows.append(element("div", hunk.header, "review-hunk"));
          for (const line of hunk.lines) {
            const change = line.mark === "+" ? "added" : line.mark === "-" ? "removed" : "";
            const code = element("code");
            code.append(element("span", line.mark, change), line.text);
            const row = element("div", null, "review-line");
            if (change) row.classList.add(change);
            row.append(element("span", line.old ?? ""), element("span", line.new ?? ""));
            if (state.detail?.canSend) {
              row.append(iconButton("quote", `変更前 ${line.old ?? "なし"}、変更後 ${line.new ?? "なし"} の行を引用`, () => quote(line)));
            } else {
              row.append(element("span"));
            }
            row.append(code);
            rows.append(row);
          }
        }
        if (!rows.childElementCount) rows.append(element("p", "表示できる行差分がありません", "muted"));
        const patch = element("div", null, "review-patch");
        patch.append(rows);
        content.replaceChildren(scrollX(patch, "変更前・変更後の行番号と差分"));
        if (state.detail?.canSend) content.prepend(button("ファイルを引用", () => quote(), "quiet"));
        loaded = true;
      } catch (error) {
        if (details.isConnected) {
          if (error?.message === "接続が解除されました") handleError(error);
          content.textContent = error.message;
        }
      } finally {
        reading = false;
      }
    });
    return details;
  }

  async function showGit(commitError = null) {
    const request = ++reviewRequest;
    const base = place;
    const current = () => request === reviewRequest && mode === "git" && dialog.open && base === place;
    const requestedScope = scope;
    body.replaceChildren(loading());
    clearFailure();
    let status;
    try {
      status = await rpc("phone.review", { ...base, repository, scope: requestedScope });
    } catch (error) {
      if (current()) {
        body.replaceChildren();
        fail(error);
      }
      return;
    }
    if (!current()) return;
    if (!status.repository) {
      $("workspace-review-controls").replaceChildren();
      body.replaceChildren(element("p", "Git のフォルダではありません", "muted"));
      return;
    }
    repository = status.repository;
    const query = { ...base, repository: status.repository, scope: requestedScope };
    const update = () => showGit();
    const controls = $("workspace-review-controls");
    controls.replaceChildren();
    const choices = [
      ["リポジトリ", status.repositories.map(root => [root, root]), repository, value => { repository = value; }],
      ["差分の種類", [["working", "作業中"], ["staged", "ステージ"], ["unstaged", "未ステージ"]], scope, value => { scope = value; }],
    ];
    for (const [label, options, selected, selectValue] of choices) {
      const select = element("select");
      select.setAttribute("aria-label", label);
      select.append(...options.map(([value, text]) => new Option(text, value, false, value === selected)));
      select.addEventListener("change", () => { selectValue(select.value); update(); });
      const control = element("span", null, "select-control");
      control.append(select, icon("chevron-down"));
      controls.append(control);
    }
    $("workspace-actions").replaceChildren(iconButton("refresh-cw", "更新", update));
    const sections = [];
    if (status.branch) sections.push(element("h3", status.branch));
    const files = element("div", null, "diff-list");
    for (const file of status.files) files.append(fileReview(file, query));
    if (!status.files.length) files.append(element("p", "変更はありません", "muted"));
    sections.push(files);
    if (query.scope === "working" && status.files.length) {
      const form = element("form", null, "form");
      const message = element("textarea");
      message.rows = 2;
      message.placeholder = "コミットメッセージ";
      message.setAttribute("aria-label", "コミットメッセージ");
      const actions = element("div", null, "form-actions");
      let committing = false;
      const commit = push => async event => {
        event?.preventDefault?.();
        if (!current() || !form.isConnected || committing) return;
        const text = message.value.trim();
        if (!text) return fail(new Error("コミットメッセージを入力してください"));
        committing = true;
        for (const control of actions.children) control.disabled = true;
        try {
          await rpc("phone.commit", { ...query, message: text, push });
          if (current()) await showGit();
        } catch (error) {
          if (current()) await showGit(error);
        }
      };
      const submit = button("コミット", commit(false));
      const pushButton = button("コミットして push", commit(true), "primary");
      actions.append(submit, pushButton);
      form.append(message, actions);
      form.addEventListener("submit", commit(false));
      sections.push(form);
    }
    const currentPull = element("div");
    const pullSection = element("div");
    body.replaceChildren(currentPull, ...sections, pullSection);
    if (commitError) fail(commitError);
    try {
      const pulls = await rpc("phone.prs", query);
      if (!pullSection.isConnected) return;
      if (pulls.current) {
        const pr = pulls.current;
        const link = element("a", null, "row");
        link.append(element("span", `#${pr.number} ${pr.title}`));
        if (/^https?:\/\//i.test(pr.url)) {
          link.href = pr.url;
          link.target = "_blank";
          link.rel = "noopener noreferrer";
        }
        const summary = [["passed", "成功"], ["pending", "実行中"], ["failed", "失敗"]]
          .map(([state, label]) => [label, pr.checks.filter(check => check.state === state).length])
          .filter(([, count]) => count).map(([label, count]) => `${label} ${count}`);
        currentPull.append(link);
        if (summary.length) currentPull.append(element("p", summary.join(" · "), "muted"));
        for (const check of pr.checks.filter(check => check.state === "failed")) {
          currentPull.append(element("p", check.name, "status-error"));
        }
      }
      if (pulls.prs.length) {
        const list = element("div", null, "rows");
        for (const pr of pulls.prs) {
          const row = button(null, () => {
            dialog.close();
            startFromPull(base, query.repository, pr);
          }, "row");
          row.append(element("span", `#${pr.number} ${pr.title}`), icon("chevron-right"));
          list.append(row);
        }
        pullSection.append(element("h3", "オープンな PR"), list);
      }
    } catch (error) {
      if (pullSection.isConnected && error?.message === "接続が解除されました") handleError(error);
    }
  }

  function open(next = "files", path = null) {
    if (dialog.open) return;
    place = where();
    if (!place) return;
    mode = next;
    route = state.route;
    repository = undefined;
    scope = "working";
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
    route = state.route;
    repository = undefined;
    scope = "working";
    mode = "files";
    opened = path;
    directory = path.split("/").slice(0, -1).join("/");
    drawTabs();
    dialog.showModal();
    $("workspace-title").textContent = path.split("/").at(-1);
    body.replaceChildren(loading());
    showFile(path).catch(error => {
      opened = null;
      fail(error);
      listFiles(directory).catch(() => {});
    });
  }

  dialog.addEventListener("close", () => {
    stopTerminal();
    reviewRequest += 1;
    $("workspace-review-controls").replaceChildren();
  });
  return { open, openFile };
}
