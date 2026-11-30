const $ = id => document.getElementById(id);
const show = (id, visible) => { $(id).hidden = !visible; };
const labels = {
  starting: "起動中", running: "実行中", waitingApproval: "承認待ち",
  completed: "完了", failed: "失敗", interrupted: "停止", exited: "終了",
};
const providers = {
  codex: "Codex", claude: "Claude", opencode: "OpenCode",
  cursor: "Cursor", grok: "Grok", devin: "Devin",
};
const providerName = id => providers[id] || id;
const revoked = new Error("接続が解除されました");
const unreachable = new Error("PC に接続できません");
const invalidReply = new Error("PC の応答を読めません");
const target = thread => ({ key: thread.key, threadId: thread.threadId });
const state = {
  connected: false, projects: [], detail: null, earlier: [], route: "", target: null,
  marked: null, timer: null, revision: 0, drafts: new Map(), collapsed: new Set(),
};
let nextId = 0;
let socket;
let socketRetryAt = 0;

function element(tag, text, className) {
  const node = document.createElement(tag);
  if (text != null) node.textContent = text;
  if (className) node.className = className;
  return node;
}

function button(text, action, className) {
  const node = element("button", text, className);
  node.type = "button";
  node.addEventListener("click", action);
  return node;
}

function errorMessage(error, id = "error") {
  $(id).textContent = error?.message || "";
  show(id, Boolean(error));
}

function rpcFrame(method, body) {
  return { id: String(++nextId), method, body };
}

function readReply(frame, reply) {
  if (reply.id !== frame.id) throw invalidReply;
  if (reply.error === "unauthorized") throw revoked;
  if (reply.error) throw new Error(reply.error);
  return reply.body;
}

async function request(url, options) {
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 10000);
  try {
    const reply = await fetch(url, {
      ...options, method: "POST", cache: "no-store", redirect: "error", signal: controller.signal,
    });
    return { status: reply.status, data: await reply.json() };
  } catch {
    throw unreachable;
  } finally {
    clearTimeout(timeout);
  }
}

async function rpc(method, body = {}) {
  const frame = rpcFrame(method, body);
  const { status, data } = await request("/phone", {
    headers: { "Content-Type": "application/json" }, body: JSON.stringify(frame),
  });
  if (status === 401) throw revoked;
  if (status !== 200) throw invalidReply;
  return readReply(frame, data);
}

function socketRead(method, body) {
  const frame = rpcFrame(method, body);
  if (!socket || socket.readyState >= WebSocket.CLOSING) {
    const url = new URL("/phone", location.href);
    url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
    socket = new WebSocket(url);
  }
  const connection = socket;
  return new Promise((resolve, reject) => {
    function finish(error, reply) {
      clearTimeout(timeout);
      connection.removeEventListener("open", send);
      connection.removeEventListener("message", received);
      connection.removeEventListener("close", closed);
      connection.removeEventListener("error", closed);
      if (error) reject(error);
      else resolve(reply);
    }
    function closed() { finish(unreachable); }
    function send() { connection.send(JSON.stringify(frame)); }
    function received(event) {
      try { finish(null, readReply(frame, JSON.parse(event.data))); }
      catch (error) { finish(error); }
    }
    const timeout = setTimeout(closed, 3500);
    connection.addEventListener("message", received);
    connection.addEventListener("close", closed);
    connection.addEventListener("error", closed);
    if (connection.readyState === WebSocket.OPEN) send();
    else connection.addEventListener("open", send, { once: true });
  });
}

async function liveRead(method, body) {
  if (Date.now() >= socketRetryAt) {
    try {
      return await socketRead(method, body);
    } catch (error) {
      if (error !== unreachable && error !== invalidReply && !(error instanceof SyntaxError)) throw error;
      socket?.close();
      socket = null;
      socketRetryAt = Date.now() + 5000;
    }
  }
  return rpc(method, body);
}

function threadHash(thread) {
  const route = new URLSearchParams({ thread: thread.key });
  if (thread.threadId) route.set("id", thread.threadId);
  return "#" + route;
}

function heading(title, subtitle = "") {
  $("title").textContent = title;
  $("context").textContent = subtitle;
  show("context", Boolean(subtitle));
  document.title = title === "hisyocode" ? title : title + " · hisyocode";
}

function showPair() {
  state.connected = false;
  state.projects = [];
  state.detail = null;
  state.earlier = [];
  state.route = "";
  state.target = null;
  state.marked = null;
  state.drafts.clear();
  state.collapsed.clear();
  turnOptions.clear();
  state.revision += 1;
  clearTimeout(state.timer);
  socket?.close();
  socket = null;
  for (const id of ["turns", "approvals", "queue", "list", "diff-files"]) $(id).replaceChildren();
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  $("prompt").value = "";
  $("photos").value = "";
  heading("hisyocode");
  for (const id of ["back", "list", "conversation", "alerts", "show-diff"]) show(id, false);
  show("logo", true);
  show("pair", true);
  badge(0);
}

async function pair(code) {
  if (!/^[A-Za-z0-9_-]{16,256}$/.test(code)) throw new Error("共有 URL を確認");
  const name = /iPhone|iPod/.test(navigator.userAgent) ? "iPhone" : "ブラウザー";
  const { status, data } = await request("/pair", {
    headers: {
      "X-Hisyocode-Token-Scope": "phone",
      "X-Hisyocode-Pairing-Code": code,
      "X-Hisyocode-Device-Name": encodeURIComponent(name + " · ウェブアプリ"),
    },
  });
  if (status === 429) throw new Error("少し待って再試行");
  if (status !== 200 || !data.deviceId) throw new Error("PC で新しい QR を出す");
  $("pair-link").value = "";
  if (new URLSearchParams(location.hash.slice(1)).has("k")) history.replaceState(null, "", "/");
  await connect();
}

async function connect() {
  const projects = await rpc("phone.list");
  state.connected = true;
  show("pair", false);
  updateProjects(projects);
  routeToLocation();
}

function badge(count) {
  const result = count ? navigator.setAppBadge?.(count) : navigator.clearAppBadge?.();
  result?.catch(() => {});
}

function updateProjects(projects) {
  const before = JSON.stringify(state.projects);
  state.projects = projects;
  badge(projects.reduce((total, project) => total + project.unreadCount, 0));
  if (before === JSON.stringify(projects) && $("list").childElementCount) return;
  const sections = projects.map(project => {
    const section = element("section", null, "project");
    const title = element("div", null, "project-heading");
    const heading = element("h2");
    const expanded = !state.collapsed.has(project.id);
    const group = element("div", null, "thread-group");
    if (project.threads.length) {
      const toggle = button(null, () => {
        group.hidden = !group.hidden;
        toggle.setAttribute("aria-expanded", String(!group.hidden));
        if (group.hidden) state.collapsed.add(project.id);
        else state.collapsed.delete(project.id);
      }, "project-toggle");
      const chevron = element("span", "›", "chevron");
      chevron.setAttribute("aria-hidden", "true");
      toggle.setAttribute("aria-expanded", String(expanded));
      toggle.append(chevron, project.name);
      if (project.unreadCount) toggle.append(element("span", project.unreadCount, "unread-count"));
      heading.append(toggle);
    } else heading.textContent = project.name;
    title.append(heading);
    if (project.cwd) {
      const add = button("＋", () => openModel(project));
      add.setAttribute("aria-label", project.name + "にスレッドを作る");
      title.append(add);
    }
    section.append(title);
    if (project.threads.length) {
      group.hidden = !expanded;
      for (const thread of project.threads) {
        const link = element("a", null, thread.unread ? "thread unread" : "thread");
        link.href = threadHash(thread);
        if (thread.unread) link.setAttribute("aria-label", thread.title + "、未読");
        const info = element("div");
        info.append(element("span", thread.title, "thread-title"),
          element("span", providerName(thread.provider), "muted"));
        const status = element("span", labels[thread.status] || "", "state");
        status.dataset.status = thread.status;
        link.append(element("i", null, "dot"), info, status);
        group.append(link);
      }
      section.append(group);
    }
    return section;
  });
  $("list").replaceChildren(...(sections.length ? sections : [element("p", "スレッドがありません", "muted")]));
}

function routeToLocation() {
  if (!state.connected) return;
  if (state.target && state.route) state.drafts.set(state.route, $("prompt").value);
  const params = new URLSearchParams(location.hash.slice(1));
  const key = params.get("thread");
  const threadId = params.get("id");
  const thread = state.projects.flatMap(project => project.threads)
    .find(row => (threadId && row.threadId === threadId) || (key && row.key === key));
  state.route = location.hash;
  state.target = thread ? target(thread) : (key || threadId ? { key: key || "", threadId } : null);
  state.detail = null;
  state.earlier = [];
  state.marked = null;
  $("prompt").value = state.drafts.get(state.route) || "";
  $("photos").value = "";
  $("photo-button").textContent = "写真";
  for (const id of ["turns", "approvals", "queue"]) {
    $(id).replaceChildren();
    delete $(id).dataset.content;
  }
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  show("list", !state.target);
  show("conversation", Boolean(state.target));
  show("back", Boolean(state.target));
  show("logo", !state.target);
  show("show-diff", false);
  show("compose", false);
  show("older", false);
  show("alerts", !state.target && canPush);
  heading(state.target ? thread?.title || "会話" : "スレッド", thread ? providerName(thread.provider) : "");
  $("title").focus({ preventScroll: true });
  errorMessage(null);
  restartRefresh();
}

let refreshing = false;
function restartRefresh() {
  state.revision += 1;
  clearTimeout(state.timer);
  if (!refreshing && state.connected && document.visibilityState === "visible") refresh();
}

async function refresh() {
  const revision = state.revision;
  const selected = state.target;
  refreshing = true;
  let delay = 2000;
  try {
    if (selected) {
      const detail = await liveRead("phone.detail", selected);
      if (revision !== state.revision) return;
      applyDetail(detail);
      if (["running", "starting", "waitingApproval"].includes(detail.thread.status)) delay = 650;
    } else {
      const projects = await liveRead("phone.list", {});
      if (revision !== state.revision) return;
      updateProjects(projects);
    }
    if ($("error").textContent === unreachable.message) errorMessage(null);
  } catch (error) {
    if (revision === state.revision) handleError(error);
  } finally {
    refreshing = false;
    if (state.connected && document.visibilityState === "visible") {
      state.timer = setTimeout(refresh, revision === state.revision ? delay : 0);
    }
  }
}

function renderValue(id, value, render) {
  const serialized = JSON.stringify(value);
  if ($(id).dataset.content === serialized) return;
  const content = $(id);
  content.dataset.content = serialized;
  render(content);
}

function applyDetail(detail) {
  const previous = state.detail;
  const first = detail.turns[0]?.index;
  if (previous && detail.totalTurns < previous.totalTurns) state.earlier = [];
  else if (previous && first != null) {
    const lastEarlier = state.earlier.at(-1)?.index ?? -1;
    state.earlier.push(...previous.turns.filter(turn => turn.index > lastEarlier && turn.index < first));
  }
  state.detail = detail;
  state.target = target(detail.thread);
  heading(detail.thread.title,
    [providerName(detail.thread.provider), labels[detail.thread.status]].filter(Boolean).join(" · "));
  show("show-diff", true);
  show("compose", detail.canSend || detail.canInterrupt);
  show("send", detail.canSend);
  show("prompt", detail.canSend);
  show("photo-button", detail.supportsImages);
  show("choose-model", detail.canSend);
  show("send-now", detail.canSend && detail.canSendNow);
  show("interrupt", detail.canInterrupt);
  const scroll = $("transcript");
  const follow = !previous || scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 90;
  drawTurns();
  renderValue("approvals", detail.approvals, drawApprovals);
  renderValue("queue", [detail.queue, detail.canSendNow], drawQueue);
  if (follow) scroll.scrollTop = scroll.scrollHeight;
  if (!detail.thread.unread) {
    state.marked = null;
  } else {
    const observed = JSON.stringify(detail.observed);
    if (state.marked !== observed) {
      state.marked = observed;
      const route = state.route;
      rpc("phone.read", { ...state.target, observed: detail.observed }).catch(error => {
        if (state.route !== route) return;
        state.marked = null;
        handleError(error);
      });
    }
  }
}

function drawTurns() {
  const turns = [...state.earlier, ...state.detail.turns];
  show("older", turns.length < state.detail.totalTurns && turns.length > 0);
  const body = $("turns");
  const old = new Map(Array.from(body.children, node => [node.dataset.index, node]));
  const result = [];
  for (const turn of turns) {
    const index = String(turn.index);
    const serialized = JSON.stringify(turn.items);
    const prior = old.get(index);
    if (prior?.dataset.content === serialized) {
      result.push(prior);
      continue;
    }
    const block = element("div", null, "turn");
    block.dataset.index = index;
    block.dataset.content = serialized;
    for (const item of turn.items) {
      if (!item.text && !item.detail) continue;
      if (item.kind === "user") {
        block.append(element("p", item.text, "message user"));
      } else if (item.kind === "assistant") {
        block.append(markdownMessage(item.text));
      } else if (item.kind === "notice" || item.kind === "error") {
        block.append(element("p", item.text, item.kind === "error" ? "message status-error" : "message muted"));
      } else {
        const work = element("details", null, "work");
        const title = { command: "コマンド", file: "ファイル", attachment: "添付" }[item.kind] || "作業";
        work.append(element("summary", title), element("pre", [item.text, item.detail].filter(Boolean).join("\n")));
        block.append(work);
      }
    }
    result.push(block);
  }
  if (result.length !== body.children.length || result.some((node, i) => node !== body.children[i])) {
    // Move only the changed turns so focus and open work stay in place.
    let index = 0;
    for (const node of result) {
      const current = body.children[index++];
      if (node !== current) body.insertBefore(node, current || null);
    }
    while (body.children.length > result.length) body.lastElementChild.remove();
  }
}

function inlineMarkdown(node, text) {
  const markup = /(\*\*([^*\n]+)\*\*|\x60([^\x60\n]+)\x60|\[([^\]\n]+)\]\((https?:\/\/[^\s)]+)\))/g;
  let offset = 0;
  for (const match of text.matchAll(markup)) {
    node.append(text.slice(offset, match.index));
    if (match[2]) node.append(element("strong", match[2]));
    else if (match[3]) node.append(element("code", match[3]));
    else {
      const link = element("a", match[4]);
      link.href = match[5];
      link.target = "_blank";
      link.rel = "noopener noreferrer";
      node.append(link);
    }
    offset = match.index + match[0].length;
  }
  node.append(text.slice(offset));
}

function markdownMessage(text) {
  const body = element("div", null, "message assistant");
  let fence = null;
  let lines = [];
  const flush = () => {
    if (!lines.length) return;
    const content = lines.join("\n");
    if (fence) body.append(element("pre", content, "code-block"));
    else {
      const paragraph = element("p");
      inlineMarkdown(paragraph, content);
      body.append(paragraph);
    }
    lines = [];
  };
  for (const line of text.split("\n")) {
    const marker = line.trim().match(/^(\x60{3,}|~{3,})/)?.[1];
    if (fence) {
      if (marker?.startsWith(fence) && line.trim() === marker) {
        flush();
        fence = null;
      } else lines.push(line);
    } else if (marker) {
      flush();
      fence = marker;
    } else {
      const heading = line.match(/^#{1,6}\s+(.+)/)?.[1];
      if (heading) {
        flush();
        const title = element("h2");
        inlineMarkdown(title, heading);
        body.append(title);
      } else lines.push(line);
    }
  }
  flush();
  return body;
}

function drawApprovals(container) {
  const fields = state.target;
  container.replaceChildren(...state.detail.approvals.map(approval => {
    const card = element("div", null, "approval");
    card.append(element("strong", approval.kind === "input" ? "質問" : "承認待ち"));
    if (approval.detail) card.append(element("p", approval.detail));
    const approvalFields = { ...fields, id: approval.id };
    if (approval.buttons) {
      const actions = element("fieldset", null, "actions");
      for (const [label, allow] of [["許可", true], ["拒否", false]]) {
        actions.append(button(label, () => act(actions, "phone.approve", { ...approvalFields, allow }),
          allow ? "primary" : ""));
      }
      card.append(actions);
    }
    if (approval.questions.length) {
      const form = element("form", null, "form");
      const inputs = approval.questions.map(question => {
        const label = element("label", question.question || question.header);
        const select = question.options.length && !question.is_other && !question.is_secret;
        const input = element(select ? "select" : "input");
        if (select) {
          input.append(new Option("選ぶ", ""), ...question.options.map(option => new Option(option.label)));
        } else {
          input.type = question.is_secret ? "password" : "text";
        }
        input.required = true;
        label.append(input);
        form.append(label);
        return [question.id, input];
      });
      const submit = element("button", "回答", "primary");
      form.append(submit);
      form.addEventListener("submit", event => {
        event.preventDefault();
        const answers = Object.fromEntries(inputs.map(([id, input]) => [id, [input.value]]));
        act(submit, "phone.approve", { ...approvalFields, answers });
      });
      card.append(form);
    }
    return card;
  }));
}

function drawQueue(container) {
  container.replaceChildren(...state.detail.queue.map(item => {
    const card = element("div", null, "queued");
    card.append(element("strong", "順番待ち"), element("p", item.text || ("写真 " + item.images + " 枚")));
    if (item.error) card.append(element("p", item.error, "status-error"));
    const actions = element("div", null, "actions");
    if (state.detail.canSendNow) actions.append(button("今すぐ送る", event => act(event.currentTarget, "phone.queueNow", { id: item.id })));
    actions.append(button("取り消す", event => act(event.currentTarget, "phone.queueRemove", { id: item.id })));
    card.append(actions);
    return card;
  }));
}

function handleError(error, id) {
  if (error === revoked) showPair();
  errorMessage(error, error === revoked ? "error" : id);
}

async function act(control, method, fields, onSuccess) {
  if (control.disabled) return;
  control.disabled = true;
  try {
    await rpc(method, fields);
    onSuccess?.();
    errorMessage(null);
    restartRefresh();
  } catch (error) {
    handleError(error);
  } finally {
    control.disabled = false;
  }
}

async function olderTurns() {
  const control = $("older");
  const before = (state.earlier[0] || state.detail.turns[0]).index;
  const route = state.route;
  control.disabled = true;
  try {
    const page = await rpc("phone.detail", { ...state.target, before });
    if (route !== state.route) return;
    const scroll = $("transcript");
    const priorHeight = scroll.scrollHeight;
    const priorTop = scroll.scrollTop;
    state.earlier.unshift(...page.turns);
    drawTurns();
    scroll.scrollTop = priorTop + scroll.scrollHeight - priorHeight;
  } catch (error) {
    handleError(error);
  } finally {
    control.disabled = false;
  }
}

async function imagePart(file) {
  const image = await createImageBitmap(file);
  try {
    const scale = Math.min(1, 1800 / Math.max(image.width, image.height));
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(image.width * scale));
    canvas.height = Math.max(1, Math.round(image.height * scale));
    canvas.getContext("2d").drawImage(image, 0, 0, canvas.width, canvas.height);
    return { type: "image", name: file.name, dataBase64: canvas.toDataURL("image/jpeg", .8).split(",")[1] };
  } finally {
    image.close();
  }
}

function photosChanged() {
  const count = $("photos").files.length;
  $("photo-button").textContent = count ? "写真 " + count + " 枚" : "写真";
}

const turnOptions = new Map();
let picker = null;

async function send(now) {
  if (!state.detail?.canSend || $("send").disabled) return;
  const text = $("prompt").value;
  const files = Array.from($("photos").files);
  if (!text.trim() && files.length === 0) return;
  if (files.length > 4) {
    errorMessage(new Error("写真は 4 枚まで"));
    return;
  }
  const fields = state.target;
  const route = state.route;
  const options = turnOptions.get(route) || {};
  $("send").disabled = $("send-now").disabled = true;
  try {
    let images;
    try {
      images = await Promise.all(files.map(imagePart));
    } catch {
      throw new Error("写真を読めません");
    }
    const parts = text.trim() ? [{ type: "text", text }, ...images] : images;
    await rpc("phone.send", { ...fields, parts, options, now });
    if (state.route === route) {
      if ($("prompt").value === text) $("prompt").value = "";
      if (files.every((file, index) => $("photos").files[index] === file) &&
          $("photos").files.length === files.length) {
        $("photos").value = "";
        photosChanged();
      }
    } else if (state.drafts.get(route) === text) {
      state.drafts.delete(route);
    }
    errorMessage(null);
    restartRefresh();
  } catch (error) {
    handleError(error);
  } finally {
    $("send").disabled = $("send-now").disabled = false;
  }
}

async function showDiff() {
  const fields = state.target;
  const files = $("diff-files");
  files.replaceChildren(element("p", "読み込み中", "muted"));
  $("diff").showModal();
  try {
    const changes = await rpc("phone.diff", fields);
    if (!$("diff").open || fields.key !== state.target?.key) return;
    files.replaceChildren(...changes.map(change => {
      const file = element("details", null, "diff-file");
      const counts = element("span", null, "muted");
      counts.append(element("span", "+" + change.added, "added"), " ",
        element("span", "−" + change.removed, "removed"));
      const name = element("summary", change.path + " ");
      name.append(counts);
      const patch = element("pre");
      file.append(name, patch);
      file.addEventListener("toggle", async () => {
        if (!file.open || patch.dataset.loaded) return;
        patch.textContent = "読み込み中";
        try {
          const [row] = await rpc("phone.diff", { ...fields, path: change.path });
          patch.replaceChildren();
          if (!row?.patch) patch.textContent = "差分なし";
          else {
            const lines = row.patch.split("\n");
            const block = document.createDocumentFragment();
            for (const line of lines) {
              const type = line.startsWith("+") && !line.startsWith("+++") ? " added" :
                line.startsWith("-") && !line.startsWith("---") ? " removed" : "";
              block.append(element("span", line, "diff-line" + type));
            }
            patch.append(block);
          }
          patch.dataset.loaded = "true";
        } catch (error) {
          if (error === revoked) handleError(error);
          else patch.textContent = error.message;
        }
      });
      return file;
    }));
    if (!changes.length) files.append(element("p", "差分なし", "muted"));
  } catch (error) {
    if (error === revoked) handleError(error);
    else files.replaceChildren(element("p", error.message, "status-error"));
  }
}

function fillEfforts(effort = "") {
  const model = picker.models.find(row => row.id === ($("model-name").value || picker.current));
  const values = model?.efforts || [];
  $("effort").replaceChildren(new Option("既定", ""), ...values.map(value =>
    new Option(model.effortLabels?.[value] || value, value)));
  if (values.includes(effort)) $("effort").value = effort;
  show("effort-label", values.length > 0);
}

function fillModels(model = "", effort = "") {
  const provider = picker.project ? $("provider").value : picker.thread.provider;
  const location = (picker.project || picker.thread).location;
  picker.models = picker.catalog?.entries.find(row =>
    row.provider.toLowerCase() === provider.toLowerCase() && row.location.type === location.type &&
    row.location.distro === location.distro)?.models || [];
  $("model-name").replaceChildren(new Option("既定", ""), ...picker.models.map(row =>
    new Option(row.name || row.id, row.id)));
  if (picker.models.some(row => row.id === model)) $("model-name").value = model;
  fillEfforts(effort);
}

async function openModel(project) {
  const next = {
    project, thread: state.detail?.thread, current: project ? "" : state.detail?.model,
    catalog: null, models: [], route: state.route,
  };
  picker = next;
  $("model-title").textContent = project?.name || "モデル";
  $("model-submit").textContent = project ? "始める" : "選ぶ";
  $("model-submit").disabled = true;
  $("initial-prompt").value = "";
  $("provider").replaceChildren();
  show("provider-label", Boolean(project));
  show("initial-label", Boolean(project));
  errorMessage(null, "model-error");
  fillModels();
  $("model").showModal();
  const isOpen = () => picker === next && $("model").open;
  try {
    if (project) {
      const installed = (await rpc("agent.providers")).filter(row => row.availability.type === "ready");
      if (!isOpen()) return;
      $("provider").replaceChildren(...installed.map(row => new Option(providerName(row.id), row.id)));
      if (!installed.length) throw new Error("使えるエージェントがありません");
    }
    // Discovery may answer while provider model lists are still loading.
    for (let attempt = 0; attempt < 12 && isOpen(); attempt++) {
      const catalog = await rpc("agent.models", next.catalog ? { after: next.catalog.revision } : {});
      if (!isOpen()) return;
      if (catalog || !next.catalog) {
        const options = attempt === 0 && !project ? turnOptions.get(next.route) : {
          model: $("model-name").value, effort: $("effort").value,
        };
        next.catalog = catalog;
        fillModels(options?.model, options?.effort);
      }
      $("model-submit").disabled = false;
      if (next.catalog?.refreshing === false) return;
      await new Promise(resolve => setTimeout(resolve, 1000));
    }
  } catch (error) {
    if (isOpen()) handleError(error, "model-error");
  }
}

$("model-form").addEventListener("submit", async event => {
  event.preventDefault();
  const options = {};
  if ($("model-name").value) options.model = $("model-name").value;
  if ($("effort").value) options.effort = $("effort").value;
  const { project, route } = picker;
  if (!project) {
    turnOptions.set(route, options);
    $("model").close();
    return;
  }
  const initialPrompt = $("initial-prompt").value.trim() || undefined;
  const fields = { ...options, provider: $("provider").value, cwd: project.cwd, location: project.location, initialPrompt };
  $("model-submit").disabled = true;
  try {
    const started = await rpc("phone.start", fields);
    location.hash = threadHash({ key: "", threadId: started.threadId });
  } catch (error) {
    handleError(error, "model-error");
  } finally {
    $("model-submit").disabled = false;
  }
});

const hasWorker = isSecureContext && "serviceWorker" in navigator;
const canPush = location.protocol === "https:" && hasWorker &&
  "PushManager" in window && "Notification" in window && navigator.standalone !== false;
const worker = hasWorker ? navigator.serviceWorker.register("/webapp/sw.js", { scope: "/" })
  .then(() => navigator.serviceWorker.ready).catch(() => null) : null;
let pushState = null;

if (hasWorker) {
  navigator.serviceWorker.addEventListener("message", event => {
    if (event.data?.route?.startsWith("/#thread=")) location.hash = event.data.route.slice(1);
  });
}

function showPushState(enabled) {
  $("push-toggle").textContent = enabled ? "通知をオフ" : "通知をオン";
}

async function openPush() {
  pushState = null;
  $("push-toggle").disabled = true;
  showPushState(false);
  errorMessage(null, "push-error");
  $("notifications").showModal();
  try {
    const [registration, config] = await Promise.all([
      worker, rpc("phone.webPushStatus"),
    ]);
    if (!registration) throw new Error("通知を準備できません");
    const subscription = await registration.pushManager.getSubscription();
    pushState = { registration, config, subscription };
    showPushState(Boolean(subscription && config.registered));
    $("push-toggle").disabled = false;
  } catch (error) {
    handleError(error, "push-error");
  }
}

async function togglePush() {
  const { registration, config } = pushState;
  let { subscription } = pushState;
  $("push-toggle").disabled = true;
  errorMessage(null, "push-error");
  try {
    if (subscription && config.registered) {
      await rpc("phone.webPush", { subscription: null });
      config.registered = false;
      await subscription.unsubscribe();
      pushState.subscription = null;
      showPushState(false);
    } else {
      if (await Notification.requestPermission() !== "granted") throw new Error("通知の許可が必要");
      const publicKey = config.publicKey.replace(/-/g, "+").replace(/_/g, "/");
      const applicationServerKey = Uint8Array.from(atob(publicKey), c => c.charCodeAt(0));
      const oldKey = subscription?.options?.applicationServerKey;
      if (oldKey && new Uint8Array(oldKey).some((byte, index) => byte !== applicationServerKey[index])) {
        await subscription.unsubscribe();
        subscription = null;
      }
      subscription ||= await registration.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey });
      pushState.subscription = subscription;
      await rpc("phone.webPush", { subscription: subscription.toJSON() });
      config.registered = true;
      showPushState(true);
    }
  } catch (error) {
    handleError(error, "push-error");
  } finally {
    $("push-toggle").disabled = false;
  }
}

$("pair-form").addEventListener("submit", async event => {
  event.preventDefault();
  const submit = event.submitter;
  submit.disabled = true;
  try {
    const url = new URL($("pair-link").value.trim());
    if (url.origin !== location.origin || url.pathname !== "/" || url.search || url.username || url.password) {
      throw new Error("共有 URL を確認");
    }
    await pair(new URLSearchParams(url.hash.slice(1)).get("k"));
  } catch (error) {
    handleError(error instanceof TypeError ? new Error("共有 URL を確認") : error);
  } finally {
    submit.disabled = false;
  }
});
$("compose").addEventListener("submit", event => { event.preventDefault(); send(false); });
$("send-now").addEventListener("click", () => send(true));
$("photo-button").addEventListener("click", () => $("photos").click());
$("photos").addEventListener("change", photosChanged);
$("choose-model").addEventListener("click", () => openModel(null));
$("provider").addEventListener("change", () => fillModels());
$("model-name").addEventListener("change", () => fillEfforts());
$("older").addEventListener("click", olderTurns);
$("show-diff").addEventListener("click", showDiff);
$("alerts").addEventListener("click", openPush);
$("push-toggle").addEventListener("click", togglePush);
$("interrupt").addEventListener("click", event => act(event.currentTarget, "phone.interrupt", state.target));
$("back").addEventListener("click", event => {
  event.preventDefault();
  history.pushState(null, "", "/");
  routeToLocation();
});
for (const close of document.querySelectorAll("[data-close]")) {
  close.addEventListener("click", () => close.closest("dialog").close());
}
window.addEventListener("hashchange", routeToLocation);
document.addEventListener("visibilitychange", restartRefresh);
window.addEventListener("online", () => {
  if (state.connected) restartRefresh();
  else connect().catch(handleError);
});

const code = new URLSearchParams(location.hash.slice(1)).get("k");
try {
  if (code) await pair(code);
  else await connect();
} catch (error) {
  showPair();
  if (code || error !== revoked) errorMessage(error);
}
