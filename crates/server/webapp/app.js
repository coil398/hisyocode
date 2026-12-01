const $ = id => document.getElementById(id);
import { closeImage, gallery, installMarkdownImages, observeGalleries } from "./images.js";
import { markdownMessage } from "./markdown.js";

const show = (id, visible) => { $(id).hidden = !visible; };
const labels = {
  starting: "起動中…", running: "実行中…", waitingApproval: "承認待ち",
  completed: "完了", failed: "失敗", interrupted: "停止", exited: "終了",
};
const providers = {
  codex: "Codex", claude: "Claude", opencode: "OpenCode",
  cursor: "Cursor", grok: "Grok", devin: "Devin", agy: "Antigravity",
};
const providerName = id => providers[id] || id;
const revoked = new Error("接続が解除されました");
const unreachable = new Error("PC に接続できません");
const invalidReply = new Error("PC の応答を読めません");
const listLoading = new Error("スレッド一覧を読み込み中");
const target = thread => ({ key: thread.key, threadId: thread.threadId });
const state = {
  connected: false, sidebar: null, detail: null, earlier: [], route: "", target: null,
  marked: null, timer: null, revision: 0, drafts: new Map(), pendingSends: new Map(), collapsed: new Set(),
  online: false, following: true, activitySince: null, renderedQuery: null,
  connectionTimer: null, connectionSince: 0, connectionNotice: 0,
};
const cacheKey = "hisyocode-phone-sidebar";
const cache = { sidebar: null, details: [] };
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

function icon(name) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("class", "icon");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("viewBox", "0 0 24 24");
  const use = document.createElementNS(ns, "use");
  use.setAttribute("href", "#icon-" + name);
  svg.append(use);
  return svg;
}

function errorMessage(error, id = "error") {
  $(id).textContent = error?.message || "";
  show(id, Boolean(error));
}

function statusLabel(node, text, active) {
  node.textContent = text;
  node.classList.toggle("shimmer", active);
}

function setOnline(online) {
  const wasOnline = state.online;
  state.online = online;
  clearTimeout(state.connectionTimer);
  if (online) {
    $("connection").classList.remove("connection-waiting");
    $("connection").classList.remove("shimmer");
    if (!wasOnline) {
      const notice = $("connection");
      notice.textContent = "接続しました";
      notice.classList.add("connection-success");
      show("connection", true);
      clearTimeout(state.connectionNotice);
      state.connectionNotice = setTimeout(() => show("connection", false), 1800);
    } else if (!$("connection").classList.contains("connection-success")) {
      show("connection", false);
    }
  } else {
    if (wasOnline) state.connectionSince = Date.now();
    clearTimeout(state.connectionNotice);
    $("connection").classList.remove("connection-success");
    if (!state.connectionSince) state.connectionSince = Date.now();
    const updateConnectionLabel = () => {
      const waiting = Date.now() - state.connectionSince < 4000;
      statusLabel($("connection"), waiting ? "接続中…" : "PC と切断中", waiting);
      $("connection").classList.toggle("connection-waiting", waiting);
      show("connection", true);
      if (waiting) state.connectionTimer = setTimeout(updateConnectionLabel, 4000 - (Date.now() - state.connectionSince));
    };
    updateConnectionLabel();
  }
  for (const id of ["new-thread", "thread-menu", "show-diff"]) $(id).disabled = !online;
  $("compose").inert = !online;
  $("pending").inert = !online;
  for (const id of ["approvals", "queue"]) $(id).inert = !online;
}

function saveCache() {
  try { localStorage.setItem(cacheKey, JSON.stringify(cache)); }
  catch { /* The page still works with storage disabled or full. */ }
}

function cacheDetail(detail) {
  // Keep recent transcripts available locally. Pending forms and writes need a live connection.
  const snapshot = { ...detail, approvals: [], queue: [] };
  cache.details = [snapshot, ...cache.details.filter(row => row.thread.key !== detail.thread.key)].slice(0, 5);
  if (JSON.stringify(cache.details).length > 1_000_000) {
    while (cache.details.length > 1 && JSON.stringify(cache.details).length > 1_000_000) cache.details.pop();
    while (snapshot.turns.length > 1 && JSON.stringify(snapshot).length > 1_000_000) snapshot.turns = snapshot.turns.slice(1);
    if (JSON.stringify(snapshot).length > 1_000_000) cache.details.shift();
  }
  saveCache();
}

function rpcFrame(method, body) {
  return { id: String(++nextId), method, body };
}

function readReply(frame, reply) {
  if (reply.id !== frame.id) throw invalidReply;
  if (reply.error === "unauthorized") throw revoked;
  if (frame.method === "phone.list" && reply.error === listLoading.message) throw listLoading;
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
      try {
        const reply = JSON.parse(event.data);
        if (reply.id === frame.id) finish(null, readReply(frame, reply));
      }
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
  state.sidebar = null;
  state.detail = null;
  state.earlier = [];
  state.route = "";
  state.target = null;
  state.marked = null;
  state.drafts.clear();
  state.pendingSends.clear();
  state.collapsed.clear();
  turnOptions.clear();
  state.revision += 1;
  cache.sidebar = null;
  cache.details = [];
  try { localStorage.removeItem(cacheKey); } catch { /* Storage may be disabled. */ }
  setOnline(false);
  clearTimeout(state.connectionTimer);
  show("connection", false);
  clearTimeout(state.timer);
  socket?.close();
  socket = null;
  for (const id of ["turns", "approvals", "pending", "queue", "list", "diff-files"]) $(id).replaceChildren();
  if (history.state?.settings) history.replaceState(null, "", "/");
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  $("prompt").value = "";
  $("photos").value = "";
  heading("hisyocode");
  for (const id of ["back", "thread-list", "thread-status", "conversation", "open-settings", "show-diff", "thread-menu", "new-thread"]) show(id, false);
  show("startup-progress", false);
  show("logo", true);
  show("pair", true);
  badge(0);
}

async function pair(code) {
  if (!/^[A-Za-z0-9_-]{16,256}$/.test(code)) throw new Error("共有 URL を確認");
  const name = /iPhone|iPod/.test(navigator.userAgent) ? "iPhone" : "ブラウザー";
  errorMessage(null);
  state.connectionSince = Date.now();
  setOnline(false);
  $("startup-progress").dataset.stage = "connecting";
  statusLabel($("startup-label"), "PC に接続中…", true);
  show("startup-progress", true);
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
  errorMessage(null);
  state.connectionSince = Date.now();
  setOnline(false);
  $("startup-progress").dataset.stage = "connecting";
  statusLabel($("startup-label"), "PC に接続中…", true);
  show("startup-progress", true);
  show("pair", false);
  for (;;) {
    try {
      const sidebar = await rpc("phone.list");
      updateSidebar(sidebar);
      state.connected = true;
      setOnline(true);
      routeToLocation();
      show("startup-progress", false);
      restartRefresh();
      return;
    } catch (error) {
      if (error !== listLoading) throw error;
    }
    $("startup-progress").dataset.stage = "list";
    statusLabel($("startup-label"), `${listLoading.message}…`, true);
    await new Promise(resolve => setTimeout(resolve, 200));
  }
}

function restoreCache() {
  let saved;
  try { saved = JSON.parse(localStorage.getItem(cacheKey)); } catch { return false; }
  if (!Array.isArray(saved?.sidebar?.sections) || !Array.isArray(saved?.details)) return false;
  Object.assign(cache, saved);
  state.connected = true;
  state.connectionSince = Date.now();
  setOnline(false);
  updateSidebar(saved.sidebar, false);
  routeToLocation();
  return true;
}

function badge(count) {
  const result = count ? navigator.setAppBadge?.(count) : navigator.clearAppBadge?.();
  result?.catch(() => {});
}

function updateSidebar(sidebar, persist = true) {
  // A standalone server returns its owned project list in the native phone format.
  if (Array.isArray(sidebar)) {
    sidebar = {
      sections: sidebar.map(project => ({ ...project, threads: project.threads.map(thread => ({
        ...thread, agent: providerName(thread.provider), statusLabel: labels[thread.status] || "",
        subtitle: "", depth: 0,
      })) })),
      projects: sidebar.filter(project => project.cwd).map(({ id, name, cwd, location }) => ({ id, name, cwd, location })),
    };
  }
  const previous = state.sidebar;
  state.sidebar = sidebar;
  const query = $("search").value.trim().toLocaleLowerCase();
  const serialized = JSON.stringify(sidebar);
  badge(sidebar.sections.flatMap(section => section.threads).filter(thread => thread.unread).length);
  if (persist && JSON.stringify(cache.sidebar) !== serialized) {
    cache.sidebar = sidebar;
    saveCache();
  }
  show("new-thread", !state.target && sidebar.projects.length > 0);
  if (JSON.stringify(previous) === serialized && query === state.renderedQuery) return;
  state.renderedQuery = query;
  drawSidebar(sidebar.sections, query);
}

function drawSidebar(sections, query) {
  const matches = text => text.toLocaleLowerCase().includes(query);
  const groupMatches = new Set(sections.filter(section => matches(section.name)).map(section => section.id));
  const filtered = sections.map(section => ({
    ...section,
    threads: !query || groupMatches.has(section.id) || groupMatches.has(section.group) ? section.threads :
      section.threads.filter(thread => [thread.title, thread.agent, thread.subtitle].some(matches)),
  }));
  const groupsWithMatches = new Set(filtered.filter(section => section.threads.length || groupMatches.has(section.id))
    .map(section => section.group).filter(Boolean));
  const visible = filtered.filter(section => !query || section.threads.length || groupMatches.has(section.id) ||
    groupMatches.has(section.group) || groupsWithMatches.has(section.id));
  const groupIds = new Set(visible.map(section => section.group).filter(Boolean));
  const list = $("list");
  const old = new Map(Array.from(list.children, node => [node.dataset.section, node]));
  let cursor = list.firstElementChild;
  for (const section of visible) {
    const hasChildren = groupIds.has(section.id);
    const hidden = Boolean(section.group && !query && state.collapsed.has(section.group));
    const expanded = Boolean(query) || !state.collapsed.has(section.id);
    const signature = JSON.stringify([section, hasChildren, hidden, expanded]);
    let node = old.get(section.id);
    if (node?.dataset.content !== signature) {
      const replacement = sidebarSection(section, hasChildren, expanded);
      replacement.hidden = hidden;
      replacement.dataset.content = signature;
      if (node === cursor) {
        node.replaceWith(replacement);
        cursor = replacement;
      } else {
        node?.remove();
      }
      node = replacement;
    }
    if (node !== cursor) list.insertBefore(node, cursor);
    cursor = node.nextElementSibling;
    old.delete(section.id);
  }
  for (const node of old.values()) node.remove();
}

function sidebarSection(section, hasChildren, expanded) {
  const node = element("section", null, section.group ? "project project-section" : "project");
  node.dataset.section = section.id;
  if (section.group) node.dataset.group = section.group;
  if (hasChildren) node.classList.add("workspace");
  const group = element("ul", null, "thread-group");
  group.setAttribute("role", "list");
  if (section.name) {
    const header = element("div", null, "project-heading");
    const heading = element(section.group ? "h3" : "h2");
    if (hasChildren || section.threads.length) {
      const toggle = button(null, () => {
        if (state.collapsed.has(section.id)) state.collapsed.delete(section.id);
        else state.collapsed.add(section.id);
        drawSidebar(state.sidebar.sections, state.renderedQuery);
        $("list").querySelector(`[data-section="${CSS.escape(section.id)}"] button`)?.focus({ preventScroll: true });
      }, "project-toggle quiet");
      const chevron = icon("chevron-right");
      chevron.classList.add("chevron");
      toggle.setAttribute("aria-expanded", String(expanded));
      toggle.append(chevron, element("span", section.name, "section-name"));
      if (!expanded && section.unreadCount) toggle.append(element("span", section.unreadCount, "unread-count"));
      heading.append(toggle);
    } else heading.textContent = section.name;
    if (!hasChildren) {
      const count = element("span", section.threads.filter(thread => !thread.depth).length, "project-count");
      count.setAttribute("aria-hidden", "true");
      header.append(count);
    }
    header.prepend(heading);
    node.append(header);
  }
  if (section.threads.length) {
    group.hidden = !expanded;
    for (const thread of section.threads) {
      const item = element("li");
      const link = element("a", null, thread.unread ? "thread unread" : "thread");
      link.dataset.thread = thread.key;
      link.style.setProperty("--depth", Math.min(thread.depth, 3));
      link.href = threadHash(thread);
      link.addEventListener("click", event => {
        if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
        event.preventDefault();
        openThread(link.hash);
      });
      if (Object.hasOwn(providers, thread.provider)) {
        const mark = element("span", null, "provider-mark");
        mark.append(icon("provider-" + thread.provider));
        link.append(mark);
      }
      const summary = element("div", null, "thread-summary");
      const title = element("div", null, "thread-heading");
      if (thread.unread) {
        const dot = element("span", null, "unread-badge");
        dot.append(element("span", "未読", "sr-only"));
        title.append(dot);
      }
      title.append(element("span", thread.title, "thread-title"));
      const meta = element("div", null, "thread-meta");
      const subtitle = thread.subtitle || thread.agent;
      const description = element("span", subtitle, "thread-subtitle");
      description.title = subtitle;
      meta.append(description);
      if (thread.statusHint) {
        const hint = element("span", thread.statusHint, "status-hint");
        hint.classList.toggle("shimmer", isActive(thread.status));
        meta.append(hint);
      }
      const trailing = element("div", null, "thread-trailing");
      if (thread.elapsed) trailing.append(element("span", thread.elapsed, "elapsed"));
      else if (thread.updatedAt) {
        const date = new Date(thread.updatedAt);
        const time = element("time", date.toLocaleTimeString("ja-JP", { hour: "2-digit", minute: "2-digit" }));
        time.dateTime = date.toISOString();
        trailing.append(time);
      }
      if (thread.statusLabel) {
        const status = element("span", thread.statusLabel, "state");
        status.dataset.status = thread.status;
        status.classList.toggle("shimmer", isActive(thread.status));
        trailing.append(status);
      }
      summary.append(title, meta);
      link.append(summary, trailing);
      item.append(link);
      group.append(item);
    }
    node.append(group);
  }
  return node;
}

function openThread(hash) {
  history.pushState({ fromList: true }, "", hash);
  routeToLocation();
}

function routeToLocation() {
  closeImage();
  if (!state.connected) return;
  const fromConversation = Boolean(state.target);
  if (state.target && state.route) state.drafts.set(state.route, $("prompt").value);
  const params = new URLSearchParams(location.hash.slice(1));
  const key = params.get("thread");
  const threadId = params.get("id");
  const thread = state.sidebar.sections.flatMap(section => section.threads)
    .find(row => (threadId && row.threadId === threadId) || (key && row.key === key));
  state.route = location.hash;
  state.target = thread ? target(thread) : (key || threadId ? { key: key || "", threadId } : null);
  state.detail = null;
  state.earlier = [];
  state.marked = null;
  state.following = true;
  state.activitySince = null;
  $("prompt").value = state.drafts.get(state.route) || "";
  $("photos").value = "";
  photosChanged();
  resizePrompt();
  for (const id of ["turns", "approvals", "pending", "queue"]) {
    $(id).replaceChildren();
    delete $(id).dataset.content;
  }
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  $("thread-list").classList.toggle("returning", fromConversation && !state.target);
  show("thread-list", !state.target);
  show("conversation", Boolean(state.target));
  show("back", Boolean(state.target));
  show("logo", !state.target);
  show("thread-status", false);
  show("show-diff", false);
  show("thread-menu", false);
  show("activity", false);
  show("latest", false);
  show("compose", false);
  show("older", false);
  show("open-settings", true);
  syncSettings();
  show("new-thread", !state.target && state.sidebar.projects.length > 0);
  heading(state.target ? thread?.title || "会話" : "スレッド", thread?.agent || "");
  $("title").focus({ preventScroll: true });
  errorMessage(null);
  const saved = state.target && cache.details.find(row =>
    (threadId && row.thread.threadId === threadId) || (key && row.thread.key === key));
  if (saved) applyDetail(saved, false);
  restartRefresh();
}

let refreshingRevision;
function restartRefresh() {
  state.revision += 1;
  clearTimeout(state.timer);
  if (state.connected && document.visibilityState === "visible") refresh();
}

async function refresh() {
  const revision = state.revision;
  const selected = state.target;
  if (refreshingRevision === revision) return;
  refreshingRevision = revision;
  let delay = 2000;
  try {
    if (selected) {
      const read = state.detail ? liveRead : rpc;
      const detail = await read("phone.detail", { ...selected, web: true });
      if (revision !== state.revision) return;
      setOnline(true);
      applyDetail(detail);
      if (isActive(detail.thread.status)) delay = 650;
    } else {
      const sidebar = await liveRead("phone.list", {});
      if (revision !== state.revision) return;
      setOnline(true);
      updateSidebar(sidebar);
    }
    if ($("error").textContent === unreachable.message) errorMessage(null);
  } catch (error) {
    if (revision === state.revision) {
      if (error === unreachable) setOnline(false);
      else if (error !== listLoading) handleError(error);
    }
  } finally {
    if (refreshingRevision === revision) refreshingRevision = undefined;
    if (revision === state.revision && state.connected && document.visibilityState === "visible") {
      state.timer = setTimeout(refresh, delay);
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

function applyDetail(detail, fresh = true) {
  const previous = state.detail;
  const first = detail.turns[0]?.index;
  if (previous && detail.totalTurns < previous.totalTurns) state.earlier = [];
  else if (previous && first != null) {
    const lastEarlier = state.earlier.at(-1)?.index ?? -1;
    state.earlier.push(...previous.turns.filter(turn => turn.index > lastEarlier && turn.index < first));
  }
  state.detail = detail;
  state.target = target(detail.thread);
  heading(detail.thread.title, [providerName(detail.thread.provider), !detail.canSend && detail.model]
    .filter(Boolean).join(" · "));
  const status = $("thread-status");
  status.textContent = detail.thread.status === "waitingApproval" ? "要対応" : labels[detail.thread.status] || "";
  status.dataset.status = detail.thread.status;
  show("thread-status", Boolean(status.textContent));
  show("show-diff", true);
  show("thread-menu", !detail.archived);
  show("compose", !detail.archived && (detail.canSend || detail.canInterrupt));
  show("prompt", detail.canSend);
  show("photo-button", detail.supportsImages);
  show("choose-model", detail.canSend);
  updateComposer();
  resizePrompt();
  const active = ["starting", "running"].includes(detail.thread.status);
  if (active) state.activitySince = detail.turns.at(-1)?.startedAt ?? state.activitySince ?? Date.now();
  else state.activitySince = null;
  drawActivity(detail, active);
  drawTurns();
  updateElapsed();
  renderValue("approvals", detail.approvals, drawApprovals);
  renderValue("pending", detail.approvals, container => drawApprovals(container, true));
  renderValue("queue", [detail.queue, detail.canSendNow, detail.thread.status], drawQueue);
  followTranscript();
  if (!fresh) return;
  if (JSON.stringify(previous) !== JSON.stringify(detail)) cacheDetail(detail);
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

const isActive = status => ["starting", "running", "waitingApproval"].includes(status);

function drawActivity(detail, active) {
  const turn = detail.turns.at(-1);
  const label = $("activity-label");
  const activity = detail.thread.status === "running" ? turn?.activity : null;
  statusLabel(label, activity?.text || labels[detail.thread.status] || "実行中…", active);
  label.classList.toggle("mono", Boolean(activity?.monospace));
  const commands = activity && turn.commands;
  $("activity-commands").textContent = commands ? `>_ ${commands}` : "";
  show("activity-commands", Boolean(commands));
  show("activity", active);
}

function clock(start) {
  const seconds = Math.max(0, Math.floor((Date.now() - start) / 1000));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor(seconds / 60) % 60;
  const remainder = String(seconds % 60).padStart(2, "0");
  return hours ? `${hours}:${String(minutes).padStart(2, "0")}:${remainder}` : `${minutes}:${remainder}`;
}

function updateElapsed() {
  $("elapsed").textContent = state.activitySince == null ? "" : clock(state.activitySince);
  for (const time of $("turns").querySelectorAll("time[data-started]")) {
    time.textContent = clock(Number(time.dataset.started));
  }
}

function followTranscript() {
  const scroll = $("transcript");
  if (state.following) scroll.scrollTop = scroll.scrollHeight;
  show("latest", !state.following);
}

function updateComposer() {
  const detail = state.detail;
  if (!detail) return;
  const hasDraft = Boolean($("prompt").value.trim() || $("photos").files.length);
  $("compose").classList.toggle("has-draft", hasDraft);
  show("send", detail.canSend && !detail.canInterrupt);
  show("interrupt", detail.canInterrupt);
  show("queue-send", detail.canSend && detail.canInterrupt && hasDraft);
  show("send-now", detail.canSend && detail.canSendNow && hasDraft);
  const provider = detail.thread.provider;
  const options = turnOptions.get(state.route);
  const model = options?.label || detail.model;
  const label = [providerName(provider), model].filter(Boolean).join(" · ");
  const control = $("choose-model");
  if (control.title !== label) {
    const description = element("span", label);
    control.replaceChildren(...(Object.hasOwn(providers, provider) ? [icon("provider-" + provider)] : []),
      description, icon("chevron-down"));
    control.title = label;
  }
}

function resizePrompt() {
  const prompt = $("prompt");
  prompt.style.height = "0px";
  prompt.style.height = `${prompt.scrollHeight + 2}px`;
  followTranscript();
}

function drawTurns() {
  const turns = [...state.earlier, ...state.detail.turns];
  show("older", turns.length < state.detail.totalTurns && turns.length > 0);
  const body = $("turns");
  const old = new Map(Array.from(body.children, node => [node.dataset.index, node]));
  const result = [];
  for (const turn of turns) {
    const index = String(turn.index);
    const canDiff = turn !== turns.at(-1) || !isActive(state.detail.thread.status) || turn.items.some(item => item.kind === "file");
    const runningSince = turn.activity && !turn.elapsed ? turn.startedAt : undefined;
    const finalMessage = turn === turns.at(-1) && state.detail.thread.status === "interrupted"
      ? turn.items.findLastIndex(item => (item.kind === "assistant" || item.kind === "user") && item.text) : -1;
    const serialized = JSON.stringify([turn.items, turn.work_logs, turn.elapsed, runningSince, canDiff, finalMessage]);
    const prior = old.get(index);
    if (prior?.dataset.content === serialized) {
      result.push(prior);
      continue;
    }
    const block = element("div", null, "turn");
    block.dataset.index = index;
    block.dataset.content = serialized;
    const opened = new Set(Array.from(prior?.querySelectorAll("details[data-work][open]") || [],
      entry => entry.dataset.work));
    let group;
    let workDetails;
    let groupStart = 0;
    let toolImages = [];
    const finishWork = () => {
      const images = gallery(toolImages);
      if (images) block.append(images);
      toolImages = [];
      group = null;
    };
    for (const [itemIndex, item] of turn.items.entries()) {
      if (item.kind === "toolImages") {
        toolImages.push(...(item.images || []));
        continue;
      }
      if (["user", "assistant", "notice", "error", "images"].includes(item.kind)) {
        finishWork();
        groupStart = itemIndex + 1;
      }
      if (!item.text && !item.detail && !item.tool && !item.images?.length) continue;
      if (item.kind === "user") {
        const message = element("div", null, "message user");
        message.append(element("p", item.text));
        if (itemIndex === finalMessage) message.append(element("span", "中断", "message-state"));
        message.append(messageActions(item.text));
        block.append(message);
      } else if (item.kind === "assistant") {
        const message = markdownMessage(item.text, icon);
        installMarkdownImages(message, item.images);
        if (itemIndex === finalMessage) message.append(element("span", "中断", "message-state"));
        message.append(messageActions(item.text));
        block.append(message);
      } else if (item.kind === "images") {
        const images = gallery(item.images || []);
        if (images) block.append(images);
      } else if (item.kind === "notice" || item.kind === "error") {
        block.append(element("p", item.text, item.kind === "error" ? "message status-error" : "message muted"));
      } else {
        if (!group) {
          group = element("details", null, "work");
          group.dataset.work = `group-${groupStart}`;
          const header = element("summary");
          header.append(icon("terminal"), element("span", turn.work_logs?.[groupStart] || "作業"));
          if (turn.elapsed || runningSince != null) {
            const time = element("time", turn.elapsed || clock(runningSince));
            if (runningSince != null) time.dataset.started = String(runningSince);
            header.append(" · ", time);
          }
          header.append(icon("chevron-right"));
          workDetails = element("div", null, "work-content");
          group.append(header, workDetails);
          group.open = opened.has(group.dataset.work);
          block.append(group);
        }
        const entry = element(item.tool ? "details" : "div", null, "work-entry");
        if (item.tool) {
          entry.dataset.work = `tool-${itemIndex}`;
          entry.open = opened.has(entry.dataset.work);
          const summary = element("summary");
          summary.append(element(item.tool.monospace ? "code" : "span", item.tool.text));
          entry.append(summary);
          if (item.arguments) entry.append(element("pre", item.arguments));
        } else {
          const title = { attachment: "添付" }[item.kind];
          if (title) entry.append(element("strong", title));
          if (item.text) entry.append(element("pre", item.text));
        }
        if (item.detail) entry.append(element("pre", item.detail, "work-output"));
        workDetails.append(entry);
      }
    }
    finishWork();
    if (canDiff && turn.items.some(item => ["user", "file", "command"].includes(item.kind))) {
      const diff = button(null, () => showDiff(turn.index), "quiet turn-diff");
      diff.append(icon("file-diff"), "このターンの差分");
      block.append(diff);
    }
    if (prior) prior.replaceWith(block);
    result.push(block);
  }
  if (result.length !== body.children.length || result.some((node, i) => node !== body.children[i])) {
    for (const node of old.values()) if (!result.includes(node) && node.parentNode === body) node.remove();
    let index = 0;
    for (const node of result) {
      const current = body.children[index++];
      if (node !== current) body.insertBefore(node, current || null);
    }
  }
}

function messageActions(text) {
  const actions = element("details", null, "message-actions");
  const menu = element("summary", "⋯");
  menu.setAttribute("aria-label", "メッセージの操作");
  const quote = button("引用", () => {
    const prompt = $("prompt");
    const quoteText = text.split("\n").map(line => `> ${line}`).join("\n");
    prompt.value = prompt.value ? `${prompt.value}\n\n${quoteText}` : quoteText;
    prompt.dispatchEvent(new Event("input", { bubbles: true }));
    prompt.focus();
    actions.open = false;
  }, "quiet");
  const spawn = button("新しいスレッド", async () => {
    const source = state.detail && {
      thread: state.detail.thread,
      model: state.detail.model,
      effort: state.detail.effort,
      permissionMode: state.detail.permissionMode,
    };
    actions.open = false;
    await openModel(true, source, text.split("\n").map(line => `> ${line}`).join("\n"));
  }, "quiet");
  actions.append(menu, quote, spawn);
  return actions;
}

function drawApprovals(container, docked = false) {
  const fields = state.target;
  const rows = state.detail.approvals;
  container.replaceChildren(...(docked ? rows.slice(0, 1) : rows.slice(1)).map(approval => {
    const card = element("div", null, "approval");
    card.dataset.approval = approval.id;
    const label = approval.kind === "input" ? "質問" : "承認";
    const title = element("strong", null, "approval-title");
    title.append(icon("shield-alert"), docked && rows.length > 1 ? `${label} · あと ${rows.length - 1} 件` : label);
    card.append(title);
    if (approval.detail) card.append(element("pre", approval.detail, "approval-detail"));
    const approvalFields = { ...fields, id: approval.id };
    if (approval.buttons) {
      const actions = element("fieldset", null, "actions");
      for (const [label, allow] of [["拒否", false], ["許可", true]]) {
        actions.append(button(label, () => answerApproval({ ...approvalFields, allow }),
          allow ? "primary" : "quiet deny"));
      }
      card.append(actions);
    }
    if (approval.questions.length) {
      const form = element("form", null, "form");
      const inputs = approval.questions.map(question => {
        const label = element("label", question.question || question.header);
        const select = question.options.length && !question.is_secret;
        const input = element(select ? "select" : "input");
        let other;
        if (select) {
          input.append(new Option("選ぶ", ""), ...question.options.map(option => new Option(option.label, option.label)));
          if (question.is_other) {
            input.append(new Option("自由に入力", "\u0000other"));
            other = element("input");
            other.setAttribute("aria-label", question.question || question.header);
            other.hidden = true;
            input.addEventListener("change", () => {
              other.hidden = input.value !== "\u0000other";
              other.required = !other.hidden;
            });
          }
        } else {
          input.type = question.is_secret ? "password" : "text";
        }
        input.required = true;
        label.append(input);
        form.append(label);
        if (other) form.append(other);
        return [question.id, input, other];
      });
      const submit = element("button", "回答", "primary");
      form.append(submit);
      form.addEventListener("submit", event => {
        event.preventDefault();
        const answers = Object.fromEntries(inputs.map(([id, input, other]) =>
          [id, [other && !other.hidden ? other.value : input.value]]));
        answerApproval({ ...approvalFields, answers });
      });
      card.append(form);
    }
    return card;
  }));
}

const answering = new Set();
async function answerApproval(fields) {
  if (answering.has(fields.id)) return;
  answering.add(fields.id);
  const cards = [...document.querySelectorAll(".approval")].filter(card => card.dataset.approval === fields.id);
  cards.forEach(card => { card.inert = true; });
  try {
    await rpc("phone.approve", fields);
    cards.forEach(card => card.remove());
    errorMessage(null);
    restartRefresh();
  } catch (error) {
    handleError(error);
  } finally {
    answering.delete(fields.id);
    cards.forEach(card => { card.inert = false; });
  }
}

function drawQueue(container) {
  container.replaceChildren(...state.detail.queue.map(item => {
    const card = element("div", null, "queued");
    card.append(element("strong", "順番待ち"), element("p", item.text || ("写真 " + item.images + " 枚")));
    if (item.error) card.append(element("p", item.error, "status-error"));
    const actions = element("div", null, "actions");
    if (!isActive(state.detail.thread.status) || state.detail.canSendNow) actions.append(button("今すぐ送る", event => act(event.currentTarget, "phone.queueNow", { id: item.id })));
    actions.append(button("取り消す", event => act(event.currentTarget, "phone.queueRemove", { id: item.id })));
    card.append(actions);
    return card;
  }));
}

function handleError(error, id) {
  if (error === revoked) showPair();
  if (error === unreachable && state.connected) { setOnline(false); return; }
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
    const page = await rpc("phone.detail", { ...state.target, before, web: true });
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
  let image;
  let url;
  try {
    try { image = await createImageBitmap(file); } catch {
      url = URL.createObjectURL(file);
      image = new Image();
      image.src = url;
      await image.decode();
    }
    const scale = Math.min(1, 1800 / Math.max(image.width, image.height));
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(image.width * scale));
    canvas.height = Math.max(1, Math.round(image.height * scale));
    canvas.getContext("2d").drawImage(image, 0, 0, canvas.width, canvas.height);
    const dataBase64 = canvas.toDataURL("image/jpeg", .8).split(",")[1];
    if (!dataBase64) throw new Error("写真を読めません");
    return { type: "image", name: file.name.replace(/\.[^.]+$/, "") + ".jpg", dataBase64 };
  } finally {
    image?.close?.();
    if (url) URL.revokeObjectURL(url);
  }
}

function photosChanged(input = "photos", control = "photo-button") {
  const count = $(input).files.length;
  const label = count ? "写真 " + count + " 枚" : "写真";
  $(control).querySelector(".photo-count").textContent = count || "";
  $(control).setAttribute("aria-label", label);
  $(control).title = label;
  updateComposer();
}

async function promptParts(text, files) {
  if (files.length > 4) throw new Error("写真は 4 枚まで");
  let images;
  try { images = await Promise.all(files.map(imagePart)); } catch { throw new Error("写真を読めません"); }
  return text.trim() ? [{ type: "text", text }, ...images] : images;
}

const turnOptions = new Map();
let picker = null;

async function send(now) {
  if (!state.online || !state.detail?.canSend || $("send").disabled) return;
  const text = $("prompt").value;
  const files = Array.from($("photos").files);
  if (!text.trim() && files.length === 0) return;
  const fields = state.target;
  const route = state.route;
  const { model, effort } = turnOptions.get(route) || {};
  const options = { model, effort };
  $("send").disabled = $("send-now").disabled = $("queue-send").disabled = true;
  show("activity", true);
  $("activity-label").classList.remove("mono");
  show("activity-commands", false);
  statusLabel($("activity-label"), "送信中…", true);
  try {
    const parts = await promptParts(text, files);
    let attempt = state.pendingSends.get(route);
    if (!attempt || attempt.text !== text || attempt.files.length !== files.length ||
        !files.every((file, index) => file === attempt.files[index])) {
      // getRandomValues also works on the LAN HTTP origin used for phone pairing.
      const id = Array.from(crypto.getRandomValues(new Uint8Array(16)), b => b.toString(16).padStart(2, "0")).join("");
      attempt = { id, text, files };
      state.pendingSends.set(route, attempt);
    }
    await rpc("phone.send", { ...fields, parts, options, now, sendId: attempt.id });
    state.pendingSends.delete(route);
    if (state.route === route) {
      if ($("prompt").value === text) $("prompt").value = "";
      if (files.every((file, index) => $("photos").files[index] === file) &&
          $("photos").files.length === files.length) {
        $("photos").value = "";
        photosChanged();
      }
      resizePrompt();
      updateComposer();
      state.following = true;
      followTranscript();
    } else if (state.drafts.get(route) === text) {
      state.drafts.delete(route);
    }
    errorMessage(null);
    restartRefresh();
  } catch (error) {
    handleError(error);
  } finally {
    $("send").disabled = $("send-now").disabled = $("queue-send").disabled = false;
    const active = state.detail && ["starting", "running"].includes(state.detail.thread.status);
    if (state.detail) drawActivity(state.detail, Boolean(active));
    else show("activity", false);
  }
}

function drawPatch(patch, text) {
  let old = 0;
  let next = 0;
  let hunk = false;
  const fragment = document.createDocumentFragment();
  for (const line of text.replace(/\n$/, "").split("\n")) {
    if (!hunk && /^(---|\+\+\+) /.test(line)) continue;
    const range = line.match(/^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/);
    if (range) {
      old = Number(range[1]);
      next = Number(range[2]);
      hunk = true;
    }
    const mark = hunk && !range && /^[ +\-]/.test(line) ? line[0] : "";
    const row = element("span", null, "diff-line");
    if (range) row.classList.add("hunk");
    if (mark === "+") row.classList.add("added");
    if (mark === "-") row.classList.add("removed");
    row.append(element("span", [" ", "-"].includes(mark) ? old++ : "", "line-no"),
      element("span", [" ", "+"].includes(mark) ? next++ : "", "line-no"),
      element("span", mark, "line-mark"),
      element("span", mark ? line.slice(1) : line, "line-code"));
    fragment.append(row);
  }
  patch.replaceChildren(fragment);
}

async function showDiff(turn) {
  if (!state.online || !state.target || $("diff").open) return;
  const fields = turn == null ? state.target : { ...state.target, turn };
  const method = turn == null ? "phone.diff" : "phone.turnDiff";
  const dialog = $("diff");
  const files = element("div");
  const current = () => dialog.open && files.isConnected;
  $("diff-title").textContent = turn == null ? "作業ツリーの差分" : "このターンの差分";
  $("diff-files").replaceChildren(files);
  files.append(element("p", "読み込み中", "muted"));
  dialog.showModal();
  try {
    const result = await rpc(method, fields);
    if (!current()) return;
    const changes = turn == null ? result : result.files;
    files.replaceChildren(...changes.map(change => {
      const file = element("details", null, "diff-file");
      const counts = element("span", null, "muted");
      if (change.added != null) counts.append(element("span", "+" + change.added, "added"), " ");
      if (change.removed != null) counts.append(element("span", "−" + change.removed, "removed"));
      const name = element("summary");
      name.append(icon("file-diff"), element("span", change.path, "diff-path"), counts, icon("chevron-right"));
      const patch = element("pre", null, "patch");
      file.append(name, patch);
      let loading = false;
      file.addEventListener("toggle", async () => {
        if (!file.open || patch.dataset.loaded || loading) return;
        loading = true;
        patch.textContent = "読み込み中";
        patch.classList.add("shimmer");
        try {
          const response = await rpc(method, { ...fields, path: change.path });
          const [row] = turn == null ? response : response.files;
          if (row?.patch) drawPatch(patch, row.patch);
          else patch.textContent = row?.patch === "" ? "差分なし" : "差分の記録がありません";
          patch.dataset.loaded = "true";
        } catch (error) {
          if (error === revoked) handleError(error);
          else patch.textContent = error.message;
        } finally {
          loading = false;
          patch.classList.remove("shimmer");
        }
      });
      return file;
    }));
    if (!changes.length) files.append(element("p",
      turn == null || result.captured ? "差分なし" : "このターンの差分は記録されていません", "muted"));
  } catch (error) {
    if (error === revoked) handleError(error);
    else if (current()) files.replaceChildren(element("p", error.message, "status-error"));
  }
}

function fillEfforts(effort = "") {
  const model = picker.models.find(row => row.id === ($("model-name").value || picker.current)) ||
    picker.models.find(row => row.isDefault);
  const values = model?.efforts || [];
  $("effort").replaceChildren(new Option("既定", ""), ...values.map(value =>
    new Option(model.effortLabels?.[value] || value, value)));
  if (values.includes(effort)) $("effort").value = effort;
  show("effort-label", values.length > 0);
}

const permissionLabels = { Supervised: "監督", AutoEdits: "編集を許可", Auto: "自動", FullAccess: "フルアクセス" };

function fillLaunchOptions() {
  const agent = picker.agents.find(row => row.id === $("provider").value);
  const control = $("provider-control");
  control.querySelector(".launch-provider-icon")?.remove();
  if (agent && Object.hasOwn(providers, agent.id)) {
    const mark = icon("provider-" + agent.id);
    mark.classList.add("launch-provider-icon");
    control.append(mark);
  }
  const accounts = agent?.accounts || [];
  $("account").replaceChildren(new Option("既定", ""), ...accounts.map(name => new Option(name, name)));
  if (accounts.includes(agent?.defaults?.account)) $("account").value = agent.defaults.account;
  show("account-label", accounts.length > 0);
  const modes = agent?.permissions || [];
  $("permission").replaceChildren(...modes.map(mode => new Option(permissionLabels[mode], mode)));
  if (modes.includes(agent?.defaultPermission)) $("permission").value = agent.defaultPermission;
  show("permission-label", modes.length > 1);
  show("initial-photo-button", Boolean(agent?.images));
  if (!agent?.images) {
    $("initial-photos").value = "";
    photosChanged("initial-photos", "initial-photo-button");
  }
}

function fillModels(model, effort) {
  const provider = picker.project ? $("provider").value : picker.thread.provider;
  const location = (picker.project || picker.thread).location;
  picker.models = picker.catalog?.entries.find(row =>
    row.provider.toLowerCase() === provider.toLowerCase() && row.location.type === location.type &&
    row.location.distro === location.distro)?.models || [];
  if (model && !picker.models.some(row => row.id === model)) {
    picker.models = [...picker.models, { id: model, name: model, efforts: effort ? [effort] : [] }];
  }
  const defaults = picker.project && picker.agents.find(row => row.id === provider)?.defaults;
  model ??= defaults?.model;
  effort ??= defaults?.effort;
  $("model-name").replaceChildren(new Option("既定", ""), ...picker.models.map(row =>
    new Option(row.name || row.id, row.id)));
  if (picker.models.some(row => row.id === model)) $("model-name").value = model;
  fillEfforts(effort);
}

async function openModel(fresh, source = null, spawnQuote = null) {
  if (!state.online || $("model").open) return;
  const projects = fresh ? state.sidebar.projects : [];
  const project = source ? projects.find(row => row.cwd === source.thread.cwd &&
    JSON.stringify(row.location) === JSON.stringify(source.thread.location)) : projects[0];
  if (fresh && !project) return;
  const next = {
    project, thread: state.detail?.thread, current: project ? "" : state.detail?.model,
    catalog: null, models: [], route: state.route, projects, agents: [], starting: false,
    source, spawnQuote, modelEdited: Boolean(source),
  };
  picker = next;
  $("model").classList.toggle("new-thread", Boolean(project));
  $("model-title").textContent = project ? "新規スレッド" : "モデル";
  const action = source ? "開く" : project ? "送信" : "選ぶ";
  $("model-submit").setAttribute("aria-label", action);
  $("model-submit").title = action;
  $("model-submit").querySelector("span").textContent = action;
  $("model-submit").disabled = true;
  $("initial-prompt").value = spawnQuote || "";
  $("initial-photos").value = "";
  photosChanged("initial-photos", "initial-photo-button");
  show("initial-photo-button", false);
  $("provider").replaceChildren();
  $("provider-control").querySelector(".launch-provider-icon")?.remove();
  $("project").replaceChildren(...projects.map(row => new Option(row.name, row.id)));
  show("project-label", Boolean(project));
  show("provider-label", Boolean(project));
  show("launch-context", Boolean(project));
  show("initial-prompt", Boolean(project));
  show("account-label", false);
  show("permission-label", false);
  errorMessage(null, "model-error");
  fillModels();
  $("model").showModal();
  const isOpen = () => picker === next && $("model").open;
  try {
    if (project) {
      $("project").disabled = true;
      let installed;
      try {
        installed = await rpc("phone.options", { cwd: project.cwd });
      } finally {
        if (isOpen()) $("project").disabled = false;
      }
      if (!isOpen()) return;
      next.agents = installed;
      $("provider").replaceChildren(...installed.map(row => new Option(providerName(row.id), row.id)));
      if (!installed.length) throw new Error("使えるエージェントがありません");
      fillLaunchOptions();
      if (source && installed.some(row => row.id === source.thread.provider)) {
        $("provider").value = source.thread.provider;
        fillLaunchOptions();
        if (source.permissionMode && installed.find(row => row.id === source.thread.provider)?.permissions.includes(source.permissionMode)) {
          $("permission").value = source.permissionMode;
        }
      }
    }
    // Discovery may answer while provider model lists are still loading.
    for (let attempt = 0; attempt < 12 && isOpen(); attempt++) {
      const catalog = await rpc("agent.models", next.catalog ? { after: next.catalog.revision } : {});
      if (!isOpen()) return;
      if (!next.starting && (catalog || !next.catalog)) {
        const options = next.source ? next.source : next.project && !next.modelEdited ? undefined :
          attempt === 0 && !next.project ? turnOptions.get(next.route) : {
            model: $("model-name").value, effort: $("effort").value,
          };
        next.catalog = catalog;
        fillModels(options?.model, options?.effort);
      }
      $("model-submit").disabled = next.starting || next.loadingOptions || Boolean(next.project && !next.agents.length);
      if (next.catalog?.refreshing === false) return;
      await new Promise(resolve => setTimeout(resolve, 1000));
    }
  } catch (error) {
    if (isOpen()) handleError(error, "model-error");
  }
}

$("model-form").addEventListener("submit", async event => {
  event.preventDefault();
  if (!state.online || picker.starting) return;
  const options = {};
  if ($("model-name").value) options.model = $("model-name").value;
  if ($("effort").value) options.effort = $("effort").value;
  const current = picker;
  const { project, route } = current;
  if (!project) {
    const label = options.model ? $("model-name").selectedOptions[0].textContent : "";
    turnOptions.set(route, { ...options, label });
    updateComposer();
    $("model").close();
    return;
  }
  const text = $("initial-prompt").value;
  const photos = $("initial-photos").files;
  if (!current.spawnQuote && !text.trim() && !photos.length) return;
  const fields = { ...options, provider: $("provider").value, cwd: project.cwd, location: project.location,
    permissionMode: $("permission").value || "Supervised", accountProfile: $("account").value || null };
  current.starting = true;
  $("model-submit").disabled = true;
  try {
    const parts = current.spawnQuote ? [] : await promptParts(text, Array.from(photos));
    const started = await rpc("phone.start", { ...fields, parts });
    if (state.route !== route) return;
    openThread(threadHash({ key: "", threadId: started.threadId }));
    if (current.spawnQuote) {
      state.drafts.set(location.hash, text + "\n\n");
      $("prompt").value = text + "\n\n";
      resizePrompt();
      updateComposer();
      $("prompt").focus();
    }
    if (started.sendError) {
      $("prompt").value = text;
      $("photos").files = photos;
      photosChanged();
      errorMessage(new Error(started.sendError));
    }
  } catch (error) {
    handleError(error, "model-error");
  } finally {
    current.starting = false;
    if (picker === current) $("model-submit").disabled = false;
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

async function loadPush() {
  const [registration, config] = await Promise.all([worker, rpc("phone.webPushStatus")]);
  if (!registration) throw new Error("通知を準備できません");
  const subscription = await registration.pushManager.getSubscription();
  pushState = { registration, config, subscription };
  return Boolean(subscription && config.registered);
}

async function togglePush() {
  const { registration, config } = pushState;
  let { subscription } = pushState;
  if (subscription && config.registered) {
    await rpc("phone.webPush", { subscription: null });
    config.registered = false;
    await subscription.unsubscribe();
    pushState.subscription = null;
    return false;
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
    return true;
  }
}

let settingsView;
function syncSettings() {
  if (!settingsView && (!history.state?.settings || $("open-settings").hidden)) return;
  settingsView ??= import("./settings.js").then(({ installSettings }) => installSettings({
    rpc, element, button, icon, canPush, loadPush, togglePush, disconnect: showPair,
    error(problem, id) {
      if (problem === revoked) handleError(problem);
      else errorMessage(problem, id);
    },
    activeProject() {
      return state.sidebar?.projects.find(project => project.cwd === state.detail?.thread.cwd &&
        JSON.stringify(project.location) === JSON.stringify(state.detail.thread.location))?.id;
    },
  })).catch(() => {
    settingsView = null;
    if (!history.state?.settings) return;
    const { settings, ...previous } = history.state;
    history.replaceState(previous, "");
    errorMessage(new Error("設定を開けません"));
  });
  settingsView.then(sync => sync?.());
}
$("open-settings").addEventListener("click", () => {
  if (history.state?.settings) return;
  history.pushState({ ...history.state, settings: true }, "");
  syncSettings();
});

$("pair-form").addEventListener("submit", async event => {
  event.preventDefault();
  const submit = $("pair-submit");
  submit.disabled = true;
  try {
    const url = new URL($("pair-link").value.trim());
    if (url.origin !== location.origin || url.pathname !== "/" || url.search || url.username || url.password) {
      throw new Error("共有 URL を確認");
    }
    await pair(new URLSearchParams(url.hash.slice(1)).get("k"));
  } catch (error) {
    showPair();
    errorMessage(error instanceof TypeError ? new Error("共有 URL を確認") : error);
  } finally {
    submit.disabled = false;
  }
});
for (const [input, submit] of [["prompt", "send"], ["initial-prompt", "model-submit"]]) {
  $(input).addEventListener("keydown", event => {
    if (event.key !== "Enter" || event.isComposing || event.keyCode === 229 ||
        event.shiftKey !== appearance.get("shiftEnter") || event.altKey || event.ctrlKey || event.metaKey) return;
    event.preventDefault();
    $(submit).click();
  });
}
$("compose").addEventListener("submit", event => { event.preventDefault(); send(false); });
$("send-now").addEventListener("click", () => send(true));
$("queue-send").addEventListener("click", () => send(false));
$("photo-button").addEventListener("click", () => $("photos").click());
$("photos").addEventListener("change", () => photosChanged());
$("initial-photo-button").addEventListener("click", () => $("initial-photos").click());
$("initial-photos").addEventListener("change", () => photosChanged("initial-photos", "initial-photo-button"));
$("choose-model").addEventListener("click", () => openModel(false));
$("new-thread").addEventListener("click", () => openModel(true));
$("project").addEventListener("change", async () => {
  const current = picker;
  const project = current.projects.find(row => row.id === $("project").value);
  current.project = project;
  current.modelEdited = false;
  current.loadingOptions = true;
  $("model-submit").disabled = true;
  try {
    const agents = await rpc("phone.options", { cwd: project.cwd });
    if (picker !== current || picker.project !== project || !$("model").open) return;
    const provider = $("provider").value;
    current.agents = agents;
    $("provider").replaceChildren(...agents.map(row => new Option(providerName(row.id), row.id)));
    if (agents.some(row => row.id === provider)) $("provider").value = provider;
    fillModels();
    fillLaunchOptions();
    current.loadingOptions = false;
    $("model-submit").disabled = agents.length === 0;
    errorMessage(agents.length ? null : new Error("使えるエージェントがありません"), "model-error");
  } catch (error) {
    if (picker === current && picker.project === project) handleError(error, "model-error");
  }
});
$("provider").addEventListener("change", () => {
  picker.modelEdited = false;
  fillModels();
  fillLaunchOptions();
});
$("model-name").addEventListener("change", () => {
  picker.modelEdited = true;
  fillEfforts();
});
$("effort").addEventListener("change", () => { picker.modelEdited = true; });
$("older").addEventListener("click", olderTurns);
$("show-diff").addEventListener("click", () => showDiff());
$("interrupt").addEventListener("click", event => act(event.currentTarget, "phone.interrupt", state.target));
$("search").addEventListener("input", () => {
  if (state.sidebar) updateSidebar(state.sidebar, false);
});
$("prompt").addEventListener("input", () => { resizePrompt(); updateComposer(); });
$("transcript").addEventListener("scroll", () => {
  const scroll = $("transcript");
  state.following = scroll.scrollHeight - scroll.clientHeight - scroll.scrollTop <= 24;
  show("latest", !state.following);
});
$("latest").addEventListener("click", () => { state.following = true; followTranscript(); });
setInterval(updateElapsed, 1000);

function backToList() {
  if (history.state?.fromList) history.back();
  else {
    history.replaceState(null, "", "/");
    routeToLocation();
  }
}

$("back").addEventListener("click", event => { event.preventDefault(); backToList(); });

if (navigator.standalone || matchMedia("(display-mode: standalone)").matches) {
  const conversation = $("conversation");
  let edgeStart;
  conversation.addEventListener("touchstart", event => {
    const touch = event.touches[0];
    edgeStart = event.touches.length === 1 && touch.clientX <= 24 ? touch : null;
  }, { passive: true });
  conversation.addEventListener("touchcancel", () => { edgeStart = null; });
  conversation.addEventListener("touchend", event => {
    const touch = event.changedTouches[0];
    if (edgeStart && event.touches.length === 0 && touch.identifier === edgeStart.identifier) {
      const distance = touch.clientX - edgeStart.clientX;
      if (distance > 64 && distance > 2 * Math.abs(touch.clientY - edgeStart.clientY)) backToList();
    }
    edgeStart = null;
  }, { passive: true });
}

$("thread-menu").addEventListener("click", () => {
  if (!state.detail) return;
  $("thread-name").value = state.detail.thread.title;
  $("archive").textContent = "アーカイブ";
  errorMessage(null, "thread-error");
  $("thread-settings").showModal();
});

async function editThread(method, fields) {
  const current = state.detail.thread;
  const route = state.route;
  $("rename-form").inert = true;
  try {
    await rpc(method, { ...target(current), ...fields });
    const archived = method === "phone.archive";
    if (archived) {
      cache.details = cache.details.filter(detail => detail.thread.key !== current.key);
      saveCache();
    }
    if (state.route !== route) return;
    $("thread-settings").close();
    if (archived) backToList();
    else restartRefresh();
  } catch (error) {
    handleError(error, "thread-error");
  } finally {
    $("rename-form").inert = false;
  }
}

$("rename-form").addEventListener("submit", event => {
  event.preventDefault();
  const title = $("thread-name").value.trim();
  if (title) editThread("phone.rename", { title });
});
$("archive").addEventListener("click", () => {
  if ($("archive").textContent === "アーカイブ") $("archive").textContent = "アーカイブする";
  else editThread("phone.archive", {});
});
for (const close of document.querySelectorAll("[data-close]")) {
  close.addEventListener("click", () => close.closest("dialog").close());
}
const locationChanged = () => {
  if ($("startup-progress").hidden && state.route !== location.hash) routeToLocation();
  else syncSettings();
};
window.addEventListener("hashchange", locationChanged);
window.addEventListener("popstate", locationChanged);
document.addEventListener("visibilitychange", restartRefresh);
window.addEventListener("online", () => {
  if (state.connected) restartRefresh();
  else if ($("startup-progress").hidden) start();
});
window.addEventListener("offline", () => setOnline(false));

if (!CSS.supports("(animation-timeline: scroll()) and (animation-range: 0% 100%) and (timeline-scope: --list-scroll)")) {
  const list = $("thread-list");
  list.addEventListener("scroll", () => {
    document.body.classList.toggle("compact-list-title", list.scrollTop >= 48);
  }, { passive: true });
}

if (window.visualViewport) {
  const viewport = window.visualViewport;
  const fitViewport = () => {
    if (viewport.scale !== 1) return;
    const style = document.documentElement.style;
    document.body.toggleAttribute("data-keyboard", viewport.height > 0 && window.innerHeight - viewport.height > 100);
    if (viewport.height > 0) {
      style.setProperty("--viewport-height", `${viewport.height}px`);
      style.setProperty("--viewport-top", `${viewport.offsetTop}px`);
    } else {
      style.removeProperty("--viewport-height");
      style.removeProperty("--viewport-top");
    }
    followTranscript();
  };
  viewport.addEventListener("resize", fitViewport);
  viewport.addEventListener("scroll", fitViewport);
  fitViewport();
}

export async function start() {
  observeGalleries($("turns"));
  state.connectionSince = Date.now();
  setOnline(false);
  const code = new URLSearchParams(location.hash.slice(1)).get("k");
  try {
    if (code) await pair(code);
    else if (restoreCache()) {
      show("startup-progress", false);
      restartRefresh();
    }
    else await connect();
  } catch (error) {
    showPair();
    if (code || error !== revoked) errorMessage(error);
  }
}
