const $ = id => document.getElementById(id);
import { closeImage, gallery, installMarkdownImages, observeGalleries } from "./images.js";
import { markdownMessage } from "./markdown.js";
import { installShare } from "./share.js";
import { installWorkspace } from "./workspace.js";

const show = (id, visible) => {
  const node = $(id);
  if (node.hidden === Boolean(visible)) node.hidden = !visible;
};
const threadStatusName = thread => thread.statusLabel || "";
const providers = {
  codex: "Codex", claude: "Claude", opencode: "OpenCode",
  cursor: "Cursor", grok: "Grok", devin: "Devin", agy: "Antigravity", deepseek: "DeepSeek", sakana: "Sakana Code",
};
const providerName = id => providers[id] || id;
const providerId = name => ({ antigravity: "agy", "cursor-agent": "cursor", "sakana code": "sakana" })[name.toLowerCase()] || name.toLowerCase();
const revoked = new Error("接続が解除されました");
const pairingFailed = "PC につながりません。共有 URL と PC の接続サーバーを確認してください";
const unreachable = new Error(pairingFailed);
const invalidReply = new Error("PC の応答を読めません");
const listLoading = new Error("スレッド一覧を読み込み中");
const target = thread => ({ key: thread.key, threadId: thread.threadId });
const state = {
  connected: false, sidebar: null, detail: null, earlier: [], route: "", target: null,
  marked: null, timer: null, revision: 0, drafts: new Map(), outbox: [], collapsed: new Set(), opened: new Set(),
  online: false, following: true, renderedQuery: null,
  visibleTimes: new Set(), elapsedTimer: null,
  connectionTimer: null, connectionSince: 0, connectionNotice: 0, connectionNoticeRemaining: 0,
  connectionNoticeUntil: 0,
};
const cacheKey = "hisyocode-phone-sidebar";
const launchKey = "hisyocode-phone-launch";
const wide = matchMedia("(min-width: 900px)");
const touchPrimary = matchMedia("(hover: none) and (pointer: coarse)").matches;
const connectionNoticeDuration = 4000;
const cache = { sidebar: null, details: [] };
let nextId = 0;
let socket;
let socketRetryAt = 0;
let workspace;
let share;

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
  if (error) {
    const close = button(null, () => errorMessage(null, id), "icon-button");
    close.title = "閉じる";
    close.setAttribute("aria-label", close.title);
    close.append(icon("x"));
    $(id).replaceChildren(icon("circle-alert"), element("span", error.message), close);
  }
  show(id, Boolean(error));
}

function savedLaunch() {
  try { return JSON.parse(localStorage.getItem(launchKey)) || {}; } catch { return {}; }
}

function savedLaunchOptions(provider) {
  return savedLaunch().agents?.[provider];
}

function rememberLaunch(fields) {
  try {
    const saved = savedLaunch();
    saved.provider = fields.provider;
    saved.agents ||= {};
    saved.agents[fields.provider] = {
      model: fields.model || "", effort: fields.effort || "", permissionMode: fields.permissionMode || "",
    };
    localStorage.setItem(launchKey, JSON.stringify(saved));
  } catch { /* Storage may be disabled. */ }
}

function statusLabel(node, text, active) {
  if (node.textContent !== text) node.textContent = text;
  node.classList.toggle("shimmer", active);
}

function setThreadStatus(node, status, text) {
  let label = node.querySelector(".state-text");
  if (!label) {
    const dot = element("span", null, "state-dot");
    dot.setAttribute("aria-hidden", "true");
    label = element("span", null, "state-text");
    node.append(dot, label);
  }
  if (label.textContent !== text) label.textContent = text;
  if (node.dataset.status !== status) node.dataset.status = status;
}

// The page keeps retrying. This only says why the conversation is still empty.
function drawUnread(text) {
  if (!state.target || state.detail || $("turns").textContent === text) return;
  $("turns").replaceChildren(element("p", text, "empty-page"));
}

function setOnline(online) {
  const wasOnline = state.online;
  state.online = online;
  clearTimeout(state.connectionTimer);
  if (online) {
    show("reconnect", false);
    $("connection").classList.remove("connection-waiting");
    if (!wasOnline) {
      const notice = $("connection");
      statusLabel($("connection-label"), "接続しました", false);
      notice.classList.add("connection-success");
      show("connection", true);
      clearTimeout(state.connectionNotice);
      state.connectionNoticeRemaining = connectionNoticeDuration;
      startConnectionNotice();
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
      statusLabel($("connection-label"), waiting ? "接続中" : "PC と切断中", waiting);
      $("connection").classList.toggle("connection-waiting", waiting);
      show("reconnect", !waiting);
      drawUnread(waiting ? "読み込み中…" : "PC と切断中のため、会話を表示できません");
      show("connection", true);
      if (waiting) state.connectionTimer = setTimeout(updateConnectionLabel, 4000 - (Date.now() - state.connectionSince));
    };
    updateConnectionLabel();
  }
  for (const id of ["new-thread", "empty-new-thread", "show-diff", "open-workspace"]) $(id).disabled = !online;
  $("compose").inert = !online;
  $("pending").inert = !online;
  for (const id of ["approvals", "queue"]) $(id).inert = !online;
}

function startConnectionNotice() {
  state.connectionNoticeUntil = performance.now() + state.connectionNoticeRemaining;
  state.connectionNotice = setTimeout(() => show("connection", false), state.connectionNoticeRemaining);
}

const notice = $("connection");
notice.addEventListener("mouseenter", () => {
  if (!notice.classList.contains("connection-success") || notice.hidden) return;
  clearTimeout(state.connectionNotice);
  state.connectionNoticeRemaining = Math.max(0, state.connectionNoticeUntil - performance.now());
});
notice.addEventListener("mouseleave", () => {
  if (notice.classList.contains("connection-success") && !notice.hidden) startConnectionNotice();
});

$("reconnect").addEventListener("click", () => {
  state.connectionSince = Date.now();
  socketRetryAt = 0;
  setOnline(false);
  restartRefresh();
});

let viewing = !document.hidden;
const visibleMotion = new IntersectionObserver(entries => {
  for (const { target, isIntersecting } of entries) {
    target.toggleAttribute("data-in-view", isIntersecting);
    if (target.matches("time[data-started]")) {
      if (isIntersecting) state.visibleTimes.add(target);
      else state.visibleTimes.delete(target);
    }
  }
  updateElapsed();
});
const motionTargets = ".spinner, .shimmer, .state, #connection-label, time[data-started]";
function observeMotion(node, observe) {
  if (node.nodeType !== Node.ELEMENT_NODE) return;
  const candidates = [...node.querySelectorAll(motionTargets)];
  if (node.matches(motionTargets)) candidates.unshift(node);
  for (const candidate of candidates) {
    if (observe) visibleMotion.observe(candidate);
    else if (!candidate.isConnected) {
      visibleMotion.unobserve(candidate);
      state.visibleTimes.delete(candidate);
    }
  }
}

// Copy a fresh rendering into the nodes on screen. Replacing them restarts their animations.
// Listeners stay with the old nodes, so both sides must act on the same thing.
function syncNode(node, fresh) {
  for (const { name, value } of fresh.attributes) {
    if (name !== "open" && node.getAttribute(name) !== value) node.setAttribute(name, value);
  }
  for (const { name } of [...node.attributes]) {
    if (name !== "open" && name !== "data-in-view" && !fresh.hasAttribute(name)) node.removeAttribute(name);
  }
  let child = node.firstChild;
  for (const next of [...fresh.childNodes]) {
    const current = child;
    if (!current) {
      node.append(next);
      continue;
    }
    child = current.nextSibling;
    if (current.nodeName !== next.nodeName || current.dataset?.work !== next.dataset?.work) current.replaceWith(next);
    else if (next.nodeType === Node.ELEMENT_NODE) syncNode(current, next);
    else if (current.data !== next.data) current.data = next.data;
  }
  while (child) {
    const next = child.nextSibling;
    child.remove();
    child = next;
  }
  if (node.matches(motionTargets)) visibleMotion.observe(node);
  else if (node.hasAttribute("data-in-view")) {
    visibleMotion.unobserve(node);
    node.removeAttribute("data-in-view");
    state.visibleTimes.delete(node);
  }
}

document.addEventListener("pointerdown", () => delete document.documentElement.dataset.keyboardNav, true);
document.addEventListener("keydown", () => { document.documentElement.dataset.keyboardNav = ""; }, true);
document.addEventListener("visibilitychange", () => {
  viewing = !document.hidden;
  document.documentElement.toggleAttribute("data-background", !viewing);
  updateElapsed();
});
document.addEventListener("toggle", event => {
  if (event.target instanceof HTMLDialogElement) updateElapsed();
}, true);
document.documentElement.toggleAttribute("data-background", !viewing);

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

class RpcRejection extends Error {}

function readReply(frame, reply, sidebarEdit = false) {
  if (reply.id !== frame.id) throw invalidReply;
  if (reply.error === "unauthorized") {
    throw sidebarEdit ? new RpcRejection(revoked.message) : revoked;
  }
  if (frame.method === "phone.list" && reply.error === listLoading.message) throw listLoading;
  if (typeof reply.error === "string" && reply.error) throw new RpcRejection(reply.error);
  if (reply.error != null || !Object.hasOwn(reply, "body")) throw invalidReply;
  return reply.body;
}

const slowMethods = ["phone.commit", "phone.git", "phone.gitFile", "phone.review", "phone.prs", "phone.projectTask"];

const sidebarEdits = [];
const savedPinChanges = [];
let sendingSidebarEdits = false;
let sidebarRequest = 0;
let appliedSidebarRequest = 0;

async function fetchSidebar(read, isCurrent = () => true, project = null) {
  const request = ++sidebarRequest;
  const lastSavedPin = savedPinChanges.at(-1);
  const reply = await read("phone.list", { ...(project && { project }), open: [...state.opened] });
  if (request <= appliedSidebarRequest || !isCurrent()) return false;
  appliedSidebarRequest = request;
  const coveredPins = savedPinChanges.indexOf(lastSavedPin) + 1;
  savedPinChanges.splice(0, coveredPins);
  if (project && !Array.isArray(reply)) {
    const { projectBoard, projectBoardError, ...sidebar } = reply;
    updateSidebar(sidebar);
    if (projectBoard) renderProjectBoard(projectBoard);
    else if (projectBoardError) renderValue("project-board", projectBoardError, panel =>
      panel.replaceChildren(element("p", projectBoardError, "status-error")));
  } else {
    updateSidebar(reply);
  }
  return true;
}

async function flushSidebarEdits() {
  if (sendingSidebarEdits || !state.online) return;
  sendingSidebarEdits = true;
  let changed = false;
  try {
    while (sidebarEdits.length) {
      const edit = sidebarEdits[0];
      const { method, body } = edit;
      try {
        await rpc(method, body, true);
        if (sidebarEdits[0] !== edit) return;
        changed = true;
        if (method === "phone.pinThread") savedPinChanges.push(edit);
      } catch (error) {
        if (sidebarEdits[0] !== edit) return;
        if (!(error instanceof RpcRejection)) {
          setOnline(false);
          break;
        }
        handleError(error);
      }
      sidebarEdits.shift();
      if (!state.online || !state.connected) break;
    }
    if (changed && state.online) {
      await fetchSidebar(liveRead, () => state.connected);
    }
  } catch (error) {
    if (error === unreachable) setOnline(false);
    else if (error !== listLoading) handleError(error);
  } finally {
    sendingSidebarEdits = false;
  }
}

async function request(url, options, limit = 10000) {
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), limit);
  let reply;
  let body;
  try {
    reply = await fetch(url, {
      ...options, method: "POST", cache: "no-store", redirect: "error", signal: controller.signal,
    });
    body = await reply.text();
  } catch {
    throw unreachable;
  } finally {
    clearTimeout(timeout);
  }
  try {
    return { status: reply.status, data: JSON.parse(body) };
  } catch (error) {
    if (!(error instanceof SyntaxError)) throw error;
    return { status: reply.status, data: null };
  }
}

async function rpc(method, body = {}, sidebarEdit = false) {
  const frame = rpcFrame(method, body);
  const { status, data } = await request("/phone", {
    headers: { "Content-Type": "application/json" }, body: JSON.stringify(frame),
  }, slowMethods.includes(method) ? 120000 : 10000);
  if (data === null) throw unreachable;
  if (data?.id === frame.id && (status === 200 || typeof data.error === "string" && data.error)) {
    return readReply(frame, data, sidebarEdit);
  }
  if (status === 401) throw revoked;
  throw invalidReply;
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
  if ($("title").textContent !== title) $("title").textContent = title;
  if ($("context").textContent !== subtitle) $("context").textContent = subtitle;
  show("context", Boolean(subtitle));
  const windowTitle = title === "hisyocode" ? title : title + " · hisyocode";
  if (document.title !== windowTitle) document.title = windowTitle;
}

function showPair() {
  state.connected = false;
  state.sidebar = null;
  state.detail = null;
  state.earlier = [];
  state.route = "";
  state.target = null;
  state.project = null;
  state.marked = null;
  state.drafts.clear();
  state.outbox.forEach(dropSent);
  sidebarEdits.length = 0;
  savedPinChanges.length = 0;
  appliedSidebarRequest = sidebarRequest;
  state.collapsed.clear();
  state.opened.clear();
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
  for (const id of ["turns", "approvals", "pending", "outbox", "queue", "list", "diff-files", "project-board"]) $(id).replaceChildren();
  if (history.state?.settings) history.replaceState(null, "", "/");
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  setPromptText($("prompt"), "");
  $("photos").value = "";
  heading("hisyocode");
  for (const id of ["back", "thread-list", "thread-status", "conversation", "project-board", "open-settings", "show-diff", "open-workspace", "thread-menu", "new-thread"]) show(id, false);
  show("startup-progress", false);
  show("logo", true);
  show("pair", true);
  badge(0);
}

async function pair(code) {
  if (!/^[A-Za-z0-9_-]{16,256}$/.test(code)) throw unreachable;
  const name = /iPhone|iPod/.test(navigator.userAgent) ? "iPhone" : "ブラウザー";
  errorMessage(null);
  state.connectionSince = Date.now();
  setOnline(false);
  statusLabel($("startup-label"), "接続中", false);
  show("startup-progress", true);
  const { status, data } = await request("/pair", {
    headers: {
      "X-Hisyocode-Token-Scope": "phone",
      "X-Hisyocode-Pairing-Code": code,
      "X-Hisyocode-Device-Name": encodeURIComponent(name + " · ウェブアプリ"),
    },
  });
  if (status === 429) throw new Error("接続できませんでした。少し待ってから再試行してください");
  if (status !== 200 || !data?.deviceId) throw new Error("接続できませんでした。PC で新しい QR を出してください");
  $("pair-link").value = "";
  const route = new URLSearchParams(location.hash.slice(1));
  if (route.has("k")) {
    route.delete("k");
    history.replaceState(null, "", String(route) ? "/#" + route : "/");
  }
  await connect();
}

async function connect() {
  errorMessage(null);
  state.connectionSince = Date.now();
  setOnline(false);
  statusLabel($("startup-label"), "接続中", false);
  show("startup-progress", true);
  show("pair", false);
  for (;;) {
    try {
      if (!await fetchSidebar(rpc)) return;
      state.connected = true;
      setOnline(true);
      routeToLocation({ freshList: true });
      show("startup-progress", false);
      return;
    } catch (error) {
      if (error !== listLoading) throw error;
    }
    statusLabel($("startup-label"), listLoading.message, false);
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

const isPinSection = id => id === "host-pins" || id === "pinned" || id.endsWith("/pinned");
const comparePins = (a, b) => a.pin - b.pin || (a.key < b.key ? -1 : a.key > b.key ? 1 : 0);

function updateSidebar(sidebar, persist = true) {
  // A standalone server returns its owned project list in the native phone format.
  if (Array.isArray(sidebar)) {
    sidebar = {
      sections: sidebar.map(project => ({ ...project, threads: project.threads.map(thread => ({
        ...thread, agent: providerName(thread.provider),
        subtitle: "", depth: 0,
      })) })),
      projects: sidebar.filter(project => project.cwd).map(({ id, name, cwd, location }) => ({ id, name, cwd, location })),
    };
    const pinned = sidebar.sections.flatMap(section => section.threads)
      .filter(thread => thread.pin != null).sort(comparePins);
    if (pinned.length && !sidebar.sections.some(section => section.id === "host-pins")) {
      sidebar = {
        ...sidebar,
        sections: [{
          id: "host-pins", name: "ピン留め", unreadCount: pinned.filter(thread => thread.unread).length,
          threads: pinned.map(thread => ({ ...thread, depth: 0 })),
        }, ...sidebar.sections.flatMap(section => {
          const threads = section.threads.filter(thread => thread.pin == null);
          if (!threads.length && section.id.endsWith("/pinned")) return [];
          return threads.length === section.threads.length ? section : {
            ...section, threads, unreadCount: threads.filter(thread => thread.unread).length,
          };
        })],
      };
    }
  }
  const previous = state.sidebar;
  state.sidebar = sidebar;
  const query = $("search").value.trim().toLocaleLowerCase();
  const serialized = JSON.stringify(sidebar);
  badge(new Set(sidebar.sections.flatMap(section => section.threads).filter(thread => thread.unread).map(thread => thread.key)).size);
  if (persist && JSON.stringify(cache.sidebar) !== serialized) {
    cache.sidebar = sidebar;
    saveCache();
  }
  updateListActions();
  if (JSON.stringify(previous) === serialized && query === state.renderedQuery) return;
  state.renderedQuery = query;
  drawSidebar(sidebar.sections, query);
  markCurrent();
}

function markCurrent() {
  for (const link of $("list").querySelectorAll("a.thread")) {
    if (state.target && link.dataset.thread === state.target.key) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
}

function updateListActions() {
  const hasThreads = state.sidebar.sections.some(section => section.threads.length || section.collapsed || agentProjectId(section));
  const canLaunch = state.sidebar.projects.length > 0;
  show("empty-list", !hasThreads);
  show("empty-new-thread", canLaunch);
  show("search", hasThreads);
  show("new-thread", !state.project && (!state.target || wide.matches) && canLaunch && hasThreads);
}

function drawSidebar(sections, query) {
  const list = $("list");
  const animate = matchMedia("(prefers-reduced-motion: no-preference)").matches && !document.hidden;
  const oldPositions = new Map();
  if (animate) {
    const viewport = $("thread-list").getBoundingClientRect();
    for (const link of list.querySelectorAll(".thread")) {
      const rect = link.getBoundingClientRect();
      if (rect.top < viewport.bottom && rect.bottom > viewport.top) oldPositions.set(link.dataset.thread, rect.top);
    }
  }
  const runningKeys = new Set(sections.find(section => section.id === "working")?.threads.map(thread => thread.key));
  const workspaces = new Set(sections.map(section => section.group)
    .filter(group => group && !group.startsWith("agent-project:")));
  const parent = sections.find(section => workspaces.has(section.id) && section.name === "ワークスペース");
  const loneWorkspace = workspaces.size === 1 ? parent?.id : null;
  sections = sections.filter(section => section.id !== loneWorkspace || section.threads.length)
    .map(section => section.group ? {
      ...section,
      group: section.group === loneWorkspace ? null : section.group,
      threads: section.threads.filter(thread => !runningKeys.has(thread.key)),
    } : section);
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
  const old = new Map(Array.from(list.children, node => [node.dataset.section, node]));
  let cursor = list.firstElementChild;
  for (const section of visible) {
    const hasChildren = groupIds.has(section.id);
    const hidden = Boolean(section.group && !query && state.collapsed.has(section.group));
    const expanded = Boolean(query) || sectionOpen(section);
    const signature = JSON.stringify([section, hasChildren]);
    let node = old.get(section.id);
    if (node?.dataset.content !== signature && isPinSection(section.id) &&
        node && reorderPinnedRows(node, section)) {
      node.dataset.content = signature;
    }
    if (node?.dataset.content !== signature) {
      const previousRows = new Map(Array.from(node?.querySelectorAll(".thread") || [],
        item => [item.dataset.thread, item]));
      const keys = [...previousRows.keys()];
      const sameRows = node && keys.length === section.threads.length &&
        section.threads.every((thread, index) => thread.key === keys[index]);
      const replacement = sidebarSection(section, hasChildren, previousRows, !sameRows);
      replacement.dataset.content = signature;
      if (sameRows) syncNode(node, replacement);
      else {
        if (node === cursor) {
          node.replaceWith(replacement);
          cursor = replacement;
        } else {
          node?.remove();
        }
        node = replacement;
      }
    }
    node.hidden = hidden;
    node.querySelector(".project-toggle")?.setAttribute("aria-expanded", String(expanded));
    const group = node.querySelector(".thread-group-shell");
    if (group) { group.hidden = !expanded; group.inert = !expanded; }
    const unread = node.querySelector(".unread-count");
    if (unread) unread.hidden = expanded && (hasChildren || section.threads.length > 0);
    if (node !== cursor) list.insertBefore(node, cursor);
    cursor = node.nextElementSibling;
    old.delete(section.id);
  }
  for (const node of old.values()) node.remove();
  if (animate && oldPositions.size) {
    const shifts = Array.from(list.querySelectorAll(".thread"), link => {
      const from = oldPositions.get(link.dataset.thread);
      return [link, from === undefined ? 0 : from - link.getBoundingClientRect().top];
    }).filter(([link, shift]) => shift && !link.closest("[hidden]"));
    for (const [link, shift] of shifts) {
      link.style.setProperty("--row-shift", `${shift}px`);
      link.setAttribute("data-moved", "");
    }
  }
}

// Sections closed on the desktop arrive without rows until this device asks for them.
const sectionOpen = section => section.collapsed ? state.opened.has(section.id) : !state.collapsed.has(section.id);

function toggleSection(id) {
  const section = state.sidebar.sections.find(section => section.id === id);
  if (!section) return;
  if (sectionOpen(section)) {
    state.opened.delete(id);
    state.collapsed.add(id);
  } else {
    state.collapsed.delete(id);
    if (section.collapsed) {
      state.opened.add(id);
      restartRefresh();
    }
  }
  drawSidebar(state.sidebar.sections, state.renderedQuery);
}

// Retain the existing links and focus when only the ranks change.
const rowContent = ({ pin, ...thread }) => JSON.stringify(thread);

function reorderPinnedRows(node, section) {
  const list = node.querySelector(".thread-group");
  if (!list || list.children.length !== section.threads.length) return false;
  const rows = new Map(Array.from(list.children, item => [item.querySelector(".thread").dataset.thread, item]));
  const ordered = section.threads.map(thread => {
    const item = rows.get(thread.key);
    return item?.dataset.content === rowContent(thread) ? item : null;
  });
  if (ordered.some(row => !row)) return false;
  let cursor = list.firstElementChild;
  for (const row of ordered) {
    if (row !== cursor) {
      if (typeof list.moveBefore === "function") list.moveBefore(row, cursor);
      else list.insertBefore(row, cursor);
    }
    cursor = row.nextElementSibling;
  }
  return true;
}

function sidebarSection(section, hasChildren, previousRows, reuseStatus) {
  const node = element("section", null, section.group ? "project project-section" : "project");
  node.dataset.section = section.id;
  if (section.group) node.dataset.group = section.group;
  if (hasChildren) node.classList.add("workspace");
  const group = element("ul", null, "thread-group");
  group.setAttribute("role", "list");
  if (section.name) {
    const header = element("div", null, "project-heading");
    const heading = element(section.group ? "h3" : "h2");
    if (hasChildren || section.threads.length || section.collapsed) {
      const toggle = button(null, () => toggleSection(section.id), "project-toggle quiet");
      const chevron = icon("chevron-right");
      chevron.classList.add("chevron");
      toggle.append(chevron, element("span", section.name, "section-name"));
      if (section.unreadCount > 0) toggle.append(element("span", section.unreadCount, "unread-count"));
      heading.append(toggle);
    } else {
      heading.textContent = section.name;
      if (section.unreadCount > 0) header.append(element("span", section.unreadCount, "unread-count"));
    }
    const total = section.threads.filter(thread => !thread.depth).length;
    if (!hasChildren && total) {
      const count = element("span", total, "project-count");
      count.setAttribute("aria-hidden", "true");
      header.append(count);
    }
    header.prepend(heading);
    const project = agentProjectId(section);
    if (project) {
      header.append(button("状況", () => {
        history.pushState({ fromList: true }, "", "#" + new URLSearchParams({ project }));
        routeToLocation();
      }, "quiet"));
      const create = button(null, () => openProjectLaunch(project), "icon-button quiet");
      create.setAttribute("aria-label", "新規スレッド");
      create.title = "新規スレッド";
      create.append(icon("plus"));
      header.append(create);
    }
    node.append(header);
  }
  if (section.threads.length || section.collapsed) {
    if (section.collapsed) group.append(element("li", state.online ? "読み込み中" : "PC と切断中", "muted section-loading"));
    for (const thread of section.threads) {
      const previous = previousRows.get(thread.key);
      const item = element("li", null, "thread-entry");
      item.toggleAttribute("data-enter", !previous);
      if (isPinSection(section.id)) item.dataset.content = rowContent(thread);
      const row = element("div", null, "thread-entry-content");
      const link = element("a", null, thread.unread ? "thread unread" : "thread");
      link.dataset.thread = thread.key;
      link.style.setProperty("--depth", Math.min(thread.depth, 3));
      link.href = threadHash(thread);
      link.addEventListener("click", event => {
        if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
        event.preventDefault();
        openThread(link.hash);
      });
      const dot = element("span", null, "unread-badge");
      if (thread.unread) dot.append(element("span", "未読", "sr-only"));
      link.append(dot);
      const mark = element("span", null, "provider-mark");
      if (Object.hasOwn(providers, thread.provider)) {
        mark.title = providerName(thread.provider);
        mark.append(icon("provider-" + thread.provider));
      }
      link.append(mark);
      link.append(element("span", thread.title, "thread-title"));
      if (thread.status === "running") {
        const label = thread.sleeping ? element("span", thread.sleeping, "thread-trailing") :
          element("span", thread.elapsed || threadStatusName(thread), "thread-trailing elapsed shimmer");
        if (thread.elapsed) label.setAttribute("aria-label", `${threadStatusName(thread)} ${thread.elapsed}`);
        link.append(label);
      } else if (thread.status === "completed") {
        if (thread.completedAgo) link.append(element("span", thread.completedAgo, "thread-trailing"));
      } else if (threadStatusName(thread)) {
        const status = reuseStatus && previous?.querySelector(".state") || element("span", null, "state");
        status.classList.add("thread-trailing");
        setThreadStatus(status, thread.status, threadStatusName(thread));
        status.title = [threadStatusName(thread), thread.statusHint].filter(Boolean).join(" · ");
        link.append(status);
      }
      if (thread.subtitle) link.append(element("span", thread.subtitle, "thread-subtitle"));
      row.append(link);
      item.append(row);
      group.append(item);
    }
    const shell = element("div", null, "thread-group-shell");
    const clip = element("div", null, "disclosure-content");
    clip.append(group);
    shell.append(clip);
    node.append(shell);
  }
  return node;
}

function agentProjectId(section) {
  const prefix = "agent-project:";
  return section.id.startsWith(prefix) && !section.id.includes("/") ? section.id.slice(prefix.length) : null;
}

async function openProjectLaunch(id, board = null, coordinator = false) {
  if (!state.online) return;
  const route = state.route;
  try {
    board ??= await rpc("phone.project", { id });
    if (state.route !== route) return;
    const preferred = board.folder ? { id, name: board.folder.cwd.split(/[\\/]/).filter(Boolean).at(-1), ...board.folder } : null;
    const title = coordinator ? `${board.name}・調整役` : `${board.name} · 新規スレッド`;
    await openModel(true, null, null, preferred, { title, fields: { project: id, coordinator } });
  } catch (error) {
    if (state.route === route) handleError(error);
  }
}

function projectTaskRow(board, task, expanded) {
  const row = element("div", null, "project-task");
  const status = element("span", null, "state");
  setThreadStatus(status, task.status, task.statusLabel);
  const date = new Date(task.updatedAt);
  const time = date.toDateString() === new Date().toDateString()
    ? date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
    : date.toLocaleDateString([], { month: "2-digit", day: "2-digit" });
  const details = element("span", null, "project-task-meta");
  details.append(status, element("span", task.agent), element("time", time));
  const proposed = task.status === "proposed";
  const prompt = proposed && element("p", task.prompt, "project-task-prompt");
  let content;
  if (proposed) {
    prompt.hidden = !expanded;
    prompt.dataset.prompt = task.id;
    content = button(null, () => {
      prompt.hidden = !prompt.hidden;
      content.setAttribute("aria-expanded", String(!prompt.hidden));
    }, "quiet project-task-content");
    content.setAttribute("aria-expanded", String(expanded));
  } else if (task.key) {
    content = button(null, () => openThread(threadHash({ key: task.key })), "quiet project-task-content");
  } else {
    content = element("div", null, "project-task-content");
  }
  content.append(element("span", task.title, "project-task-title"), details);
  row.append(content);
  const actions = element("div", null, "project-task-actions");
  const rpcFields = { project: board.id, id: task.id };
  if (proposed) {
    const start = button("開始", () => act(start, "phone.projectTask", { ...rpcFields, action: "start" }), "quiet");
    const cancel = button("取り消し", () => act(cancel, "phone.projectTask", { ...rpcFields, action: "cancel" }), "quiet");
    actions.append(start, cancel);
  } else if (task.status !== "closed" && task.status !== "starting") {
    const close = button("終わりにする", () => act(close, "phone.projectTask", { ...rpcFields, action: "close" }), "quiet");
    actions.append(close);
  }
  row.append(actions);
  if (prompt) row.append(prompt);
  return row;
}

function renderProjectBoard(board) {
  heading(board.name + " · 状況");
  const panel = $("project-board");
  const finished = panel.querySelector("details")?.open ?? false;
  const expanded = new Set([...panel.querySelectorAll("[data-prompt]:not([hidden])")].map(node => node.dataset.prompt));
  renderValue("project-board", board, panel => {
    const content = element("div", null, "project-board-content");
    if (board.goal) content.append(element("p", board.goal, "project-goal muted"));
    const coordinator = element("div", null, "project-coordinator");
    if (board.coordinator) {
      coordinator.append(element("span", "調整役"), button("開く",
        () => openThread(threadHash({ key: board.coordinator })), "quiet"));
    } else {
      coordinator.append(button("調整役を開始", () => openProjectLaunch(board.id, board, true), "primary"));
    }
    content.append(coordinator);
    if (board.deliveryError) {
      const error = element("div", null, "error");
      const message = element("span");
      message.append(element("p", "報告を届けられませんでした"), element("p", board.deliveryError));
      const retry = button("もう一度送る", () => act(retry, "phone.projectTask", { project: board.id, action: "retry" }), "quiet");
      error.append(icon("circle-alert"), message, retry);
      content.append(error);
    }
    if (!board.tasks.length) {
      content.append(element("p", "仕事はまだありません", "muted"),
        element("p", "調整役に頼むと、仕事がここに並びます", "muted"));
    }
    const closed = [];
    for (const task of board.tasks) {
      const row = projectTaskRow(board, task, expanded.has(task.id));
      if (task.status === "closed") closed.push(row);
      else content.append(row);
    }
    if (closed.length) {
      const details = element("details", null, "project-finished");
      details.open = finished;
      details.append(element("summary", `終わった仕事 (${closed.length})`), ...closed);
      content.append(details);
    }
    panel.replaceChildren(content);
  });
}

function openThread(hash) {
  history.pushState({ fromList: true }, "", hash);
  routeToLocation();
}

function layoutConversation() {
  show("thread-list", !state.target && !state.project || wide.matches);
  show("conversation", !state.project && (Boolean(state.target) || wide.matches));
  updateListActions();
}

const listRefreshMs = 1200;

function routeToLocation({ freshList = false } = {}) {
  closeImage();
  if (!state.connected) return;
  const fromConversation = Boolean(state.target || state.project);
  if (state.target && state.route) state.drafts.set(state.route, promptText($("prompt")));
  const params = new URLSearchParams(location.hash.slice(1));
  const project = params.get("project");
  const key = params.get("thread");
  const threadId = params.get("id");
  const thread = state.sidebar.sections.flatMap(section => section.threads)
    .find(row => (threadId && row.threadId === threadId) || (key && row.key === key));
  state.route = location.hash;
  if (state.project !== project) {
    state.project = project;
    $("project-board").replaceChildren(element("p", "読み込み中", "muted"));
    delete $("project-board").dataset.content;
  }
  state.target = thread ? target(thread) : (key || threadId ? { key: key || "", threadId } : null);
  state.detail = null;
  state.earlier = [];
  state.marked = null;
  state.following = true;
  setPromptText($("prompt"), state.drafts.get(state.route) || "");
  $("phone-progress").hidden = true;
  $("phone-progress").replaceChildren();
  delete $("phone-progress").dataset.content;
  $("photos").value = "";
  photosChanged();
  followTranscript();
  for (const id of ["turns", "approvals", "pending", "outbox", "queue"]) {
    $(id).replaceChildren();
    delete $(id).dataset.content;
  }
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  $("thread-list").classList.toggle("returning", fromConversation && !state.target && !project && !wide.matches);
  layoutConversation();
  show("project-board", Boolean(project));
  show("back", Boolean(state.target || project));
  show("logo", !state.target && !project);
  show("thread-status", false);
  show("show-diff", false);
  show("open-workspace", false);
  show("thread-menu", false);
  show("activity", false);
  show("latest", false);
  show("compose", false);
  show("older", false);
  show("open-settings", true);
  syncSettings();
  markCurrent();
  const projectTitle = project && state.sidebar.sections.find(section => agentProjectId(section) === project)?.name;
  heading(project ? [projectTitle, "状況"].filter(Boolean).join(" · ") :
    state.target ? thread?.title || "会話" : "スレッド", thread?.agent || "");
  $("title").focus({ preventScroll: true });
  errorMessage(null);
  const saved = state.target && cache.details.find(row =>
    (threadId && row.thread.threadId === threadId) || (key && row.thread.key === key));
  if (saved) applyDetail(saved, false);
  else drawUnread("読み込み中…");
  if (freshList && !state.target && !project) {
    // connect already fetched the list. Keep queued edits immediate.
    clearTimeout(state.timer);
    if (!document.hidden) {
      flushSidebarEdits();
      state.timer = setTimeout(refresh, listRefreshMs);
    }
  } else restartRefresh();
  if (location.hash === "#share") share.open().catch(handleError);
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
      delay = isActive(detail.thread.status) ? 350 : 1200;
      if (wide.matches) {
        await fetchSidebar(liveRead, () => revision === state.revision);
        if (revision !== state.revision) return;
      }
    } else {
      await fetchSidebar(liveRead, () => revision === state.revision, state.project);
      if (revision !== state.revision) return;
      setOnline(true);
      delay = listRefreshMs;
    }
    await flushSidebarEdits();
    if (!$("error").hidden && $("error").textContent === unreachable.message) errorMessage(null);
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

// Long turns arrive in fixed parts, so position in the conversation is the turn and its part.
const compareTurns = (a, b) => a.index - b.index || (a.part || 0) - (b.part || 0);

function applyDetail(detail, fresh = true) {
  const previous = state.detail;
  const changed = !previous || JSON.stringify(previous) !== JSON.stringify(detail);
  const first = detail.turns[0];
  if (previous && detail.totalTurns < previous.totalTurns) state.earlier = [];
  else if (previous && first) {
    // Nothing in common means parts in between are missing. Older ones can be loaded again.
    if (previous.turns.length && compareTurns(previous.turns.at(-1), first) < 0) state.earlier = [];
    else {
      const lastEarlier = state.earlier.at(-1);
      state.earlier.push(...previous.turns.filter(turn =>
        (!lastEarlier || compareTurns(turn, lastEarlier) > 0) && compareTurns(turn, first) < 0));
    }
  }
  state.detail = detail;
  state.target = target(detail.thread);
  heading(detail.thread.title, [providerName(detail.thread.provider), !detail.canSend && detail.model]
    .filter(Boolean).join(" · "));
  const status = $("thread-status");
  const mirror = state.sidebar.sections.flatMap(section => section.threads)
    .find(row => row.key === detail.thread.key && row.status === detail.thread.status);
  const statusText = threadStatusName(mirror || detail.thread);
  setThreadStatus(status, detail.thread.status, statusText);
  show("thread-status", Boolean(statusText));
  show("show-diff", true);
  show("open-workspace", Boolean(detail.thread.cwd));
  show("thread-menu", !detail.archived);
  show("compose", !detail.archived && (detail.canSend || detail.canInterrupt));
  show("prompt", detail.canSend);
  show("photo-button", detail.supportsImages);
  show("choose-model", detail.canSend && detail.thread.provider !== "sakana");
  const permissions = detail.permissions || [];
  show("thread-permission-label", permissions.length > 1);
  renderValue("thread-permission", [detail.thread.key, permissions, detail.permissionLabels, detail.permissionMode], select => {
    select.replaceChildren(...permissions.map(mode =>
      new Option(detail.permissionLabels?.[mode] || mode, mode, false, mode === detail.permissionMode)));
  });
  updateComposer();
  if (changed) drawTurns();
  drawActivity(detail);
  drawProgress(detail);
  updateElapsed();
  renderValue("approvals", detail.approvals, drawApprovals);
  renderValue("pending", detail.approvals, container => drawApprovals(container, true));
  settleOutbox();
  drawOutbox();
  const queue = detail.queue.filter(row => !state.outbox.some(item => item.id === row.id));
  renderValue("queue", [queue, detail.canSendNow, detail.canSendDuringTurn, detail.canInterrupt, detail.thread.status], container => drawQueue(container, queue));
  followTranscript();
  if (!fresh) return;
  if (changed) cacheDetail(detail);
  const observed = JSON.stringify(detail.observed);
  if (state.marked !== observed) {
    state.marked = observed;
    if (detail.thread.unread) {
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

function drawActivity(detail) {
  const active = ["starting", "running"].includes(detail.thread.status) && !$("turns").querySelector(".work.is-running");
  const activity = detail.thread.status === "running" ? detail.turns.at(-1)?.activity : null;
  const label = $("activity-label");
  const text = activity?.text || (detail.thread.status === "starting" ? threadStatusName(detail.thread) : "考え中");
  statusLabel(label, active ? text : "", active);
  show("activity", active);
}

function drawProgress(detail) {
  const progress = detail.progress;
  const active = progress && isActive(progress.phase);
  const limits = detail.limits || [];
  const activity = progress?.phase === "running" ? detail.turns.at(-1)?.activity?.text : null;
  renderValue("phone-progress", [progress, limits, detail.thread.statusLabel, activity, detail.sleeping], bar => {
    bar.replaceChildren();
    if (active) {
      const summary = [detail.sleeping || activity || threadStatusName(detail.thread)];
      if (progress.approvalCount) summary.push(`承認待ち ${progress.approvalCount} 件`);
      if (progress.commands) summary.push(`コマンド ${progress.commands} 件`);
      if (progress.files) summary.push(`変更 ${progress.files} ファイル`);
      bar.append(element("span", summary.filter(Boolean).join(" · ")));
      if (progress.startedAtMs != null && !detail.sleeping) {
        const elapsed = element("span", clock(progress.startedAtMs));
        elapsed.dataset.started = progress.startedAtMs;
        elapsed.setAttribute("aria-label", "経過時間");
        bar.append(elapsed);
      }
    }
    if (limits.length) {
      const usage = element("details", null, "phone-limits");
      const remaining = limit => `${Number(limit.remainingPercent.toFixed(1))}%`;
      usage.append(element("summary", `利用枠 ${limits.map(remaining).join(" / ")}`));
      for (const limit of limits) {
        const reset = limit.resetsAtMs == null ? "" :
          ` · リセット ${new Date(limit.resetsAtMs).toLocaleString([], { month: "numeric", day: "numeric", hour: "numeric", minute: "2-digit" })}`;
        usage.append(element("div", `${limit.label} 残り ${remaining(limit)}${reset}`));
      }
      bar.append(usage);
    }
    bar.hidden = !bar.childElementCount;
  });
}

function clock(start) {
  const seconds = Math.max(0, Math.floor((Date.now() - start) / 1000));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor(seconds / 60) % 60;
  const remainder = String(seconds % 60).padStart(2, "0");
  return hours ? `${hours}:${String(minutes).padStart(2, "0")}:${remainder}` : `${minutes}:${remainder}`;
}

function updateElapsed() {
  clearTimeout(state.elapsedTimer);
  const progressTime = $("phone-progress").querySelector("[data-started]");
  if (!viewing || (!state.visibleTimes.size && !progressTime) || document.querySelector("dialog[open]")) return;
  for (const time of progressTime ? [progressTime, ...state.visibleTimes] : state.visibleTimes) {
    const text = clock(Number(time.dataset.started));
    if (time.textContent !== text) time.textContent = text;
  }
  state.elapsedTimer = setTimeout(updateElapsed, 1000);
}

function followTranscript() {
  const scroll = $("transcript");
  if (state.following) scroll.scrollTop = scroll.scrollHeight;
  show("latest", !state.following);
}

function updateComposer() {
  const detail = state.detail;
  if (!detail) return;
  const hasDraft = Boolean(promptText($("prompt")).trim() || $("photos").files.length);
  $("compose").classList.toggle("has-draft", hasDraft);
  show("send", detail.canSend && (hasDraft || !detail.canInterrupt));
  show("interrupt", !hasDraft && detail.canInterrupt);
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

function promptText(prompt) {
  // Native editing uses block elements for lines and an extra break for the caret.
  // Read the DOM so saving a draft still works when the composer is hidden.
  let text = "";
  let previousBlock = false;
  for (const node of prompt.childNodes) {
    const block = node.nodeName === "DIV" || node.nodeName === "P";
    const previous = node.previousSibling;
    if (previousBlock || (block && previous && previous.nodeName !== "BR")) text += "\n";
    if (node.nodeName === "BR") {
      if (node.nextSibling) text += "\n";
    } else if (node.nodeType === Node.ELEMENT_NODE) {
      text += promptText(node);
    } else if (node.nodeType === Node.TEXT_NODE) {
      if (node.data !== "\n" || node.nextSibling || !previous) text += node.data;
    }
    previousBlock = block;
  }
  return text;
}

function setPromptText(prompt, text) {
  prompt.textContent = text;
  prompt.toggleAttribute("data-empty", !text);
}

function focusPromptEnd(prompt) {
  prompt.focus();
  getSelection().collapse(prompt, prompt.childNodes.length);
}

const messageSources = new WeakMap();
const blockSources = new WeakMap();

// A reply grows at its end. Keep the blocks before the first change, with their images and scroll positions.
function syncReply(reply, fresh) {
  let block = reply.firstElementChild;
  for (const next of [...fresh.children]) {
    const source = blockSources.get(next);
    if (!block || source === undefined || blockSources.get(block) !== source) break;
    block = block.nextElementSibling;
    next.remove();
  }
  while (block) {
    const next = block.nextElementSibling;
    block.remove();
    block = next;
  }
  reply.append(...fresh.children);
}

function drawTurns() {
  const turns = [...state.earlier, ...state.detail.turns];
  show("older", turns.length > 0 && (turns[0].part > 0 || new Set(turns.map(turn => turn.index)).size < state.detail.totalTurns));
  const body = $("turns");
  const old = new Map(Array.from(body.children, node => [node.dataset.index, node]));
  const result = [];
  for (const turn of turns) {
    const index = `${turn.index}:${turn.part || 0}`;
    const canDiff = !turn.continues && (turn !== turns.at(-1) || !isActive(state.detail.thread.status) || turn.items.some(item => item.kind === "file"));
    const running = turn === turns.at(-1) && state.detail.thread.status === "running";
    const finalMessage = turn === turns.at(-1) && state.detail.thread.status === "interrupted"
      ? turn.items.findLastIndex(item => (item.kind === "assistant" || item.kind === "user") && item.text) : -1;
    const serialized = JSON.stringify([turn.items, turn.work_logs, turn.work_log_times, running, running && turn.activity?.text, canDiff, finalMessage]);
    const prior = old.get(index);
    if (prior?.dataset.content === serialized) {
      result.push(prior);
      continue;
    }
    const block = prior || element("div", null, "turn");
    block.dataset.index = index;
    block.dataset.content = serialized;
    block.toggleAttribute("data-enter", !prior && turn === turns.at(-1) && old.size > 0);
    const opened = new Set(Array.from(prior?.querySelectorAll("details[data-work][open]") || [],
      entry => entry.dataset.work));
    // Leave unchanged messages connected so selections and open menus survive a live update.
    let cursor = block.firstElementChild;
    const place = node => {
      if (node === cursor) cursor = cursor.nextElementSibling;
      else if (cursor) {
        const old = cursor;
        cursor = old.nextElementSibling;
        old.replaceWith(node);
      } else block.append(node);
    };
    let group;
    let workDetails;
    let groupStart = 0;
    let toolImages = [];
    const placeSame = (source, build) => {
      if (messageSources.get(cursor) === source) return place(cursor);
      const node = build();
      if (!node) return;
      messageSources.set(node, source);
      place(node);
    };
    const placeImages = images => placeSame(JSON.stringify(["images", images]), () => gallery(images));
    const finishWork = () => {
      if (group) {
        if (cursor?.dataset.work === group.dataset.work) {
          syncNode(cursor, group);
          place(cursor);
        } else place(group);
      }
      if (toolImages.length) placeImages(toolImages);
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
      if (item.kind === "user" || item.kind === "assistant") {
        const source = JSON.stringify([item.kind, item.text, item.images, itemIndex === finalMessage]);
        if (messageSources.get(cursor) === source) {
          place(cursor);
          continue;
        }
        const user = item.kind === "user";
        const message = user ? element("div", null, "message user") :
          markdownMessage(item.text, icon, path => workspace.openFile(path));
        if (user) message.append(element("p", item.text));
        else {
          installMarkdownImages(message, item.images);
          for (const block of message.children) blockSources.set(block, block.outerHTML);
        }
        if (itemIndex === finalMessage) message.append(element("span", "中断", "message-state"));
        message.append(messageActions(item.text));
        const reply = !user && cursor?.matches(".message.assistant") ? cursor : message;
        if (reply !== message) syncReply(reply, message);
        messageSources.set(reply, source);
        place(reply);
      } else if (item.kind === "images") {
        placeImages(item.images || []);
      } else if (item.kind === "notice" || item.kind === "error") {
        placeSame(JSON.stringify([item.kind, item.text]),
          () => element("p", item.text, item.kind === "error" ? "message status-error" : "message muted"));
      } else {
        if (!group) {
          group = element("details", null, "work");
          group.dataset.work = `group-${groupStart}`;
          const header = element("summary");
          const chevron = icon("chevron-right");
          chevron.classList.add("chevron");
          const label = element("span", turn.work_logs?.[groupStart] || "作業", "work-label");
          header.append(chevron, label);
          const timing = turn.work_log_times?.[groupStart];
          if (timing?.elapsed) header.append(element("time", timing.elapsed));
          if (timing?.startedAt != null) {
            const time = element("time", clock(timing.startedAt));
            time.dataset.started = String(timing.startedAt);
            header.append(time);
          }
          workDetails = element("div", null, "work-content");
          const clip = element("div", null, "disclosure-content");
          clip.append(workDetails);
          group.append(header, clip);
          group.open = opened.has(group.dataset.work);
        }
        const step = {
          command: ["terminal", "コマンドを実行"], thought: ["ellipsis", "思考"],
          file: ["file-diff", "ファイルを編集"], search: ["search", "検索"],
          web: ["globe", "ウェブを表示"], attachment: ["image", "添付"],
        }[item.kind] || ["terminal", "操作"];
        const label = item.tool?.text || step[1];
        const hasOutput = item.arguments || item.detail || (!item.tool && item.text);
        const entry = element(hasOutput ? "details" : "div", null, "work-entry");
        const header = element(hasOutput ? "summary" : "div", null, "work-step");
        header.append(icon(step[0]), element("span", label, "work-label"));
        if (hasOutput) {
          entry.dataset.work = `tool-${itemIndex}`;
          entry.open = opened.has(entry.dataset.work);
          const chevron = icon("chevron-right");
          chevron.classList.add("chevron");
          header.append(chevron);
        }
        entry.append(header);
        if (hasOutput) {
          const output = element("div", null, "work-output");
          const command = item.arguments || (!item.tool && item.text);
          if (command) output.append(element("pre", command));
          if (item.detail) output.append(element("pre", item.detail));
          const clip = element("div", null, "disclosure-content");
          clip.append(output);
          entry.append(clip);
        }
        workDetails.append(entry);
      }
    }
    if (running && group) {
      group.classList.add("is-running");
      const summary = group.firstElementChild;
      const activity = turn.activity?.text;
      if (activity) {
        summary.querySelector(".work-label").after(element("span", activity, "work-label work-current shimmer"));
        for (const label of workDetails.querySelectorAll(".work-step .work-label")) {
          if (label.textContent === activity) label.classList.add("shimmer");
        }
      } else summary.querySelector(".work-label").classList.add("shimmer");
    }
    finishWork();
    if (canDiff && (turn.part || turn.items.some(item => ["user", "file", "command"].includes(item.kind)))) {
      const diff = button(null, () => showDiff(turn.index), "quiet turn-diff");
      diff.append(icon("file-diff"), "このターンの差分");
      place(diff);
    }
    while (cursor) {
      const next = cursor.nextElementSibling;
      cursor.remove();
      cursor = next;
    }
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
  const menu = element("summary");
  menu.setAttribute("aria-label", "メッセージの操作");
  menu.append(icon("ellipsis"));
  const quote = button("引用", () => {
    const prompt = $("prompt");
    const quoteText = text.split("\n").map(line => `> ${line}`).join("\n");
    const draft = promptText(prompt);
    setPromptText(prompt, draft ? `${draft}\n\n${quoteText}` : quoteText);
    prompt.dispatchEvent(new Event("input", { bubbles: true }));
    focusPromptEnd(prompt);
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
  const shown = docked ? rows.slice(0, 1) : rows.slice(1);
  if (!shown.length) {
    for (const slot of container.children) {
      if (slot.hidden) continue;
      slot.inert = true;
      slot.hidden = true;
      Promise.allSettled(slot.getAnimations().map(animation => animation.finished)).then(() => slot.remove());
    }
    return;
  }
  container.replaceChildren(...shown.map(approval => {
    const slot = element("div", null, "approval-slot");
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
    const clip = element("div", null, "disclosure-content");
    clip.append(card);
    slot.append(clip);
    return slot;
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

function drawQueue(container, queue) {
  container.replaceChildren(...queue.map(item => {
    if (item.sending) {
      const turn = element("div", null, "turn");
      turn.append(sentMessage(item.text || "写真 " + item.images + " 枚"));
      return turn;
    }
    const card = element("div", null, "queued");
    card.append(element("strong", "キュー"), element("p", item.text || ("写真 " + item.images + " 枚")));
    if (item.error) card.append(element("p", item.error, "status-error"));
    const actions = element("div", null, "actions");
    if (!isActive(state.detail.thread.status)) actions.append(button("今すぐ送る", event => act(event.currentTarget, "phone.queueNow", { id: item.id })));
    else {
      if (state.detail.canSendDuringTurn) actions.append(button("作業中に送る", event => act(event.currentTarget, "phone.queueNow", { id: item.id })));
      if (state.detail.canInterrupt) actions.append(button("中断して送る", event => act(event.currentTarget, "phone.queueNow", { id: item.id, interrupt: true })));
    }
    actions.append(button("取り消す", event => act(event.currentTarget, "phone.queueRemove", { id: item.id })));
    card.append(actions);
    return card;
  }));
}

function handleError(error, id) {
  if (error === revoked) showPair();
  if (error === unreachable && state.connected) { setOnline(false); return; }
  if (error instanceof RpcRejection) drawUnread("会話を読み込めませんでした");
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

async function changeThreadPermission(event) {
  const select = event.currentTarget;
  const route = state.route;
  const previousMode = state.detail?.permissionMode;
  select.disabled = true;
  try {
    await rpc("phone.setPermission", { ...state.target, mode: select.value });
    if (state.route === route) errorMessage(null);
    restartRefresh();
  } catch (error) {
    if (state.route === route && state.detail) {
      select.value = previousMode;
      if (select.selectedIndex < 0) select.selectedIndex = 0;
      if (state.detail.permissionMode !== previousMode) delete select.dataset.content;
    }
    handleError(error);
  } finally {
    select.disabled = false;
  }
}

async function olderTurns() {
  const control = $("older");
  const { index: before, part: beforePart } = state.earlier[0] || state.detail.turns[0];
  const route = state.route;
  control.disabled = true;
  try {
    const page = await rpc("phone.detail", { ...state.target, before, beforePart, web: true });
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

const sameThread = (a, b) => Boolean(a && b) && (a.key && a.key === b.key || a.threadId && a.threadId === b.threadId);
const retryable = ["PC が応答しませんでした", "PC が処理中です", "PC に接続できません"];

// Where each message sits in the conversation, so an older message with the same text is not mistaken for this one.
function userMessages() {
  return [...state.earlier, ...state.detail.turns].flatMap(turn => turn.items.filter(item => item.kind === "user")
    .map((item, order) => ({ text: (item.text || "").trim(), at: [turn.index, turn.part || 0, order] })));
}

const isAfter = (a, b) => {
  const index = a.findIndex((value, index) => value !== b[index]);
  return index >= 0 && a[index] > b[index];
};

// Show the prompt at once and deliver it in the background, as the desktop does.
function send() {
  if (!state.online || !state.detail?.canSend) return;
  const text = promptText($("prompt"));
  const files = Array.from($("photos").files);
  if (!text.trim() && files.length === 0) return;
  if (files.length > 4) return errorMessage(new Error("写真は 4 枚まで"));
  const { model, effort } = turnOptions.get(state.route) || {};
  const previous = state.outbox.findLast(item => sameThread(item.target, state.target));
  const item = {
    // getRandomValues also works on the LAN HTTP origin used for phone pairing.
    id: Array.from(crypto.getRandomValues(new Uint8Array(16)), b => b.toString(16).padStart(2, "0")).join(""),
    target: state.target, text, files, urls: files.map(file => URL.createObjectURL(file)),
    options: { model, effort },
    now: state.detail.preferSteer && state.detail.canInterrupt && state.detail.canSendNow,
    after: userMessages().at(-1)?.at || [-1, 0, 0], accepted: 0, error: null,
  };
  state.outbox.push(item);
  setPromptText($("prompt"), "");
  $("photos").value = "";
  photosChanged();
  errorMessage(null);
  state.following = true;
  drawOutbox();
  item.done = Promise.resolve(previous?.done).then(() => deliver(item));
}

async function deliver(item) {
  const deadline = Date.now() + 30000;
  while (state.outbox.includes(item)) {
    try {
      item.parts ??= await promptParts(item.text, item.files);
      const { target, parts, options, now, id } = item;
      await rpc("phone.send", { ...target, parts, options, now, sendId: id });
      item.accepted = Date.now();
      if (sameThread(item.target, state.target)) restartRefresh();
      return;
    } catch (error) {
      if (!state.outbox.includes(item)) return;
      if (error === revoked) return handleError(error);
      // The PC recognizes the same sendId, so trying again never sends the prompt twice.
      if ((error === unreachable || error === invalidReply || retryable.includes(error.message)) && Date.now() < deadline) {
        await new Promise(resolve => setTimeout(resolve, 1000));
        continue;
      }
      item.error = error === unreachable ? "PC に届きませんでした" : error.message;
      if (sameThread(item.target, state.target)) drawOutbox();
      else errorMessage(new Error("送信できませんでした: " + item.error));
      return;
    }
  }
}

function dropSent(item) {
  state.outbox = state.outbox.filter(other => other !== item);
  item.urls.forEach(url => URL.revokeObjectURL(url));
}

// Hand over to the conversation or the queue as soon as either shows the prompt.
function settleOutbox() {
  const queue = new Map(state.detail.queue.map(row => [row.id, row]));
  const messages = userMessages();
  let claimed = [-1, 0, 0];
  for (const item of state.outbox.filter(item => sameThread(item.target, state.target))) {
    const row = queue.get(item.id);
    if (row?.sending) {
      item.accepted = Date.now();
      continue;
    }
    const text = item.text.trim();
    const shown = messages.find(message => isAfter(message.at, item.after) && isAfter(message.at, claimed) &&
      (message.text === text || item.files.length && message.text.includes(text)));
    if (shown) claimed = shown.at;
    // Commands and rewritten prompts never appear with the text that was sent.
    if (row || shown || item.accepted && Date.now() - item.accepted > 15000) dropSent(item);
  }
}

function sentMessage(text, urls = []) {
  const message = element("div", null, "message user");
  if (text.trim()) message.append(element("p", text));
  if (urls.length) {
    const images = element("div", null, "sent-images");
    images.append(...urls.map(url => {
      const image = element("img");
      image.src = url;
      image.alt = "写真";
      return image;
    }));
    message.append(images);
  }
  return message;
}

function drawOutbox() {
  const items = state.outbox.filter(item => sameThread(item.target, state.target));
  renderValue("outbox", items.map(item => [item.id, item.error]), container => {
    container.replaceChildren(...items.map(item => {
      const message = sentMessage(item.text, item.urls);
      if (!item.error) return message;
      const actions = element("div", null, "actions");
      actions.append(button("再送", () => {
        item.error = null;
        drawOutbox();
        item.done = deliver(item);
      }), button("入力欄に戻す", () => restoreSent(item)));
      message.append(element("p", item.error, "status-error"), actions);
      return message;
    }));
  });
  followTranscript();
}

function restoreSent(item) {
  dropSent(item);
  const draft = promptText($("prompt"));
  setPromptText($("prompt"), [draft, item.text].filter(text => text.trim()).join("\n\n"));
  if (item.files.length && !$("photos").files.length) {
    const transfer = new DataTransfer();
    for (const file of item.files) transfer.items.add(file);
    $("photos").files = transfer.files;
  }
  photosChanged();
  drawOutbox();
  focusPromptEnd($("prompt"));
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
      const path = element("span", null, "diff-path");
      change.path.split("/").forEach((part, index, parts) => {
        path.append(part + (index < parts.length - 1 ? "/" : ""));
        if (index < parts.length - 1) path.append(document.createElement("wbr"));
      });
      name.append(icon("file-diff"), path, counts, icon("chevron-right"));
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
          else patch.textContent = "";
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
  updateLaunchModel();
}

function updateLaunchModel() {
  if (!picker.project) return;
  const provider = $("provider").value;
  const model = picker.models.find(row => row.id === $("model-name").value) ||
    picker.models.find(row => row.isDefault);
  const effort = $("effort").value || model?.defaultEffort;
  const label = model?.name || model?.id || providers[provider] || "モデル";
  const control = $("launch-model-button");
  control.replaceChildren(...(Object.hasOwn(providers, provider) ? [icon("provider-" + provider)] : []),
    element("span", label));
  const level = model?.efforts?.indexOf(effort) ?? -1;
  if (level >= 0) {
    const bars = element("span", null, "effort-bars");
    bars.setAttribute("aria-hidden", "true");
    for (const [index] of model.efforts.entries()) {
      const bar = element("i");
      bar.toggleAttribute("data-filled", index <= level);
      bar.style.setProperty("--bar-step", String(index + 1));
      bars.append(bar);
    }
    control.append(bars);
  }
  control.append(icon("chevron-down"));
  control.title = [label === "モデル" ? label : `モデル · ${label}`, effort && (model?.effortLabels?.[effort] || effort)]
    .filter(Boolean).join(" · ");
  control.setAttribute("aria-label", control.title);
}

function fillLaunchOptions() {
  const agent = picker.agents.find(row => row.id === $("provider").value);
  const saved = picker.source ? null : savedLaunchOptions(agent?.id);
  const accounts = agent?.accounts || [];
  $("account").replaceChildren(new Option("既定", ""), ...accounts.map(name => new Option(name, name)));
  if (agent?.id === "claude") {
    const label = agent.lastAccount || "既定";
    $("account").prepend(new Option("前回の選択（" + label + "）", "@last"));
    $("account").value = "@last";
  } else if (accounts.includes(agent?.defaults?.account)) $("account").value = agent.defaults.account;
  show("account-label", accounts.length > 0);
  const modes = agent?.permissions || [];
  $("permission").replaceChildren(...modes.map(mode =>
    new Option(agent?.permissionLabels?.[mode] || mode, mode)));
  const permissionMode = [picker.source ? undefined : agent?.lastPermission,
    saved?.permissionMode, agent?.defaultPermission].find(mode => modes.includes(mode));
  if (permissionMode !== undefined) $("permission").value = permissionMode;
  show("permission-label", modes.length > 0);
  show("initial-photo-button", Boolean(agent?.images));
  if (!agent?.images) {
    $("initial-photos").value = "";
    photosChanged("initial-photos", "initial-photo-button");
  }
  updateLaunchModel();
}

function fillModels(model, effort) {
  const provider = picker.project ? $("provider").value : picker.thread.provider;
  show("model-label", provider !== "sakana");
  if (provider === "sakana") {
    picker.models = [];
    $("model-name").replaceChildren(new Option("既定", ""));
    fillEfforts();
    return;
  }
  const location = (picker.project || picker.thread).location;
  picker.models = picker.catalog?.entries.find(row =>
    providerId(row.provider) === providerId(provider) && row.location.type === location.type &&
    row.location.distro === location.distro)?.models || [];
  if (model && !picker.models.some(row => row.id === model)) {
    picker.models = [...picker.models, { id: model, name: model, efforts: effort ? [effort] : [] }];
  }
  const defaults = picker.project && picker.agents.find(row => row.id === provider)?.defaults;
  const saved = picker.project && !picker.source ? savedLaunchOptions(provider) : null;
  const recent = picker.project && !picker.source ? picker.agents.find(row => row.id === provider)?.recent : null;
  if (model === undefined && saved && Object.hasOwn(saved, "model")) model = saved.model;
  if (effort === undefined && saved && Object.hasOwn(saved, "effort")) effort = saved.effort;
  model ??= recent?.model;
  effort ??= recent?.effort;
  model ??= defaults?.model;
  effort ??= defaults?.effort;
  $("model-name").replaceChildren(new Option("既定", ""), ...picker.models.map(row =>
    new Option(row.name || row.id, row.id)));
  if (picker.models.some(row => row.id === model)) $("model-name").value = model;
  fillEfforts(effort);
}

async function openModel(fresh, source = null, spawnQuote = null, preferred = null, projectLaunch = null) {
  if (!state.online || $("model").open) return;
  const fixedFolder = preferred && (preferred.repository || projectLaunch);
  const projects = fresh && fixedFolder ? [preferred] : fresh ? state.sidebar.projects : [];
  const project = source
    ? (projects.find(row => row.cwd === source.thread.cwd &&
      JSON.stringify(row.location) === JSON.stringify(source.thread.location)) || preferred || projects[0])
    : preferred || projects[0];
  if (fresh && !project) return;
  const next = {
    project, thread: state.detail?.thread, current: project ? "" : state.detail?.model,
    catalog: null, models: [], route: state.route, projects, agents: [], starting: false,
    source, spawnQuote, projectLaunch, modelEdited: Boolean(source),
  };
  picker = next;
  $("model").classList.toggle("new-thread", Boolean(project));
  if (project) $("launch-model").querySelector(".dialog-body").append($("model-options"));
  else $("model-submit").before($("model-options"));
  show("launch-model-button", Boolean(project));
  $("model-title").textContent = projectLaunch?.title ?? (project ? "新規スレッド" : "モデル");
  const action = source ? "開く" : project ? "送信" : "選ぶ";
  $("model-submit").setAttribute("aria-label", action);
  $("model-submit").title = action;
  $("model-submit").querySelector("span").textContent = action;
  $("model-submit").disabled = true;
  setPromptText($("initial-prompt"), spawnQuote || "");
  updateLaunchDraft();
  $("initial-photos").value = "";
  photosChanged("initial-photos", "initial-photo-button");
  show("initial-photo-button", false);
  $("provider").replaceChildren();
  $("project").replaceChildren(...projects.map(row =>
    new Option(row.repository ? `${row.name} · ${row.repository}` : row.name, row.id)));
  if (project) $("project").value = project.id;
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
        installed = await rpc("phone.options", { cwd: project.cwd, location: project.location });
      } finally {
        if (isOpen()) $("project").disabled = false;
      }
      if (!isOpen()) return;
      next.agents = installed;
      $("provider").replaceChildren(...installed.map(row => new Option(providerName(row.id), row.id)));
      if (!installed.length) throw new Error("使えるエージェントがありません");
      const rememberedProvider = !source && savedLaunch().provider;
      if (installed.some(row => row.id === rememberedProvider)) $("provider").value = rememberedProvider;
      else {
        const recent = installed.find(row => row.recent);
        if (recent) $("provider").value = recent.id;
      }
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
  const text = promptText($("initial-prompt"));
  const photos = $("initial-photos").files;
  if (!current.spawnQuote && !text.trim() && !photos.length) return;
  const fields = { ...options, provider: $("provider").value, cwd: project.cwd, location: project.location,
    repository: project.repository, ...current.projectLaunch?.fields,
    permissionMode: $("permission").value || "Supervised", accountProfile: $("account").value || null };
  if (fields.provider === "claude") {
    if (fields.accountProfile === "@last") delete fields.accountProfile;
    else fields.rememberAccount = true;
  }
  current.starting = true;
  $("model-submit").disabled = true;
  try {
    const parts = current.spawnQuote ? [] : await promptParts(text, Array.from(photos));
    const started = await rpc("phone.start", { ...fields, parts });
    rememberLaunch({ ...fields, permissionMode: $("permission").value });
    if (state.route !== route) return;
    openThread(threadHash({ key: "", threadId: started.threadId }));
    if (current.spawnQuote) {
      state.drafts.set(location.hash, text + "\n\n");
      setPromptText($("prompt"), text + "\n\n");
      followTranscript();
      updateComposer();
      focusPromptEnd($("prompt"));
    }
    if (started.sendError) {
      setPromptText($("prompt"), text);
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

async function togglePush(enabled) {
  const { registration, config } = pushState;
  let { subscription } = pushState;
  if (!enabled) {
    await rpc("phone.webPush", { subscription: null });
    config.registered = false;
    await subscription?.unsubscribe();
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
      throw unreachable;
    }
    await pair(new URLSearchParams(url.hash.slice(1)).get("k"));
  } catch (error) {
    showPair();
    errorMessage(error instanceof TypeError ? unreachable : error);
  } finally {
    submit.disabled = false;
  }
});
for (const [input, submit] of [["prompt", "send"], ["initial-prompt", "model-submit"]]) {
  const prompt = $(input);
  prompt.addEventListener("keydown", event => {
    if (touchPrimary) return;
    if (event.key !== "Enter" || event.isComposing || event.keyCode === 229 ||
        event.shiftKey !== appearance.get("shiftEnter") || event.altKey || event.ctrlKey || event.metaKey) return;
    event.preventDefault();
    $(submit).click();
  });
  prompt.addEventListener("input", () => prompt.toggleAttribute("data-empty", !promptText(prompt)));
  prompt.addEventListener("beforeinput", event => {
    if (event.inputType.startsWith("format")) event.preventDefault();
  });
  prompt.addEventListener("drop", event => event.preventDefault());
}
for (const [input, photos, buttonId, errorId, launch] of [
  ["prompt", "photos", "photo-button", "error", false],
  ["initial-prompt", "initial-photos", "initial-photo-button", "model-error", true],
]) {
  const prompt = $(input);
  prompt.addEventListener("paste", event => {
    event.preventDefault();
    const clipboard = event.clipboardData;
    if (!clipboard) return;
    const text = clipboard.getData("text/plain");
    if (text) {
      if (document.activeElement !== prompt) focusPromptEnd(prompt);
      document.execCommand("insertText", false, text);
    }
    let images = Array.from(clipboard.files || []).filter(file => file.type.startsWith("image/"));
    if (!images.length) {
      images = Array.from(clipboard.items || [])
        .filter(item => item.kind === "file" && item.type.startsWith("image/"))
        .map(item => item.getAsFile()).filter(Boolean);
    }
    if (!images.length) return;
    if ($(buttonId).hidden) {
      errorMessage(new Error("写真は送れません"), errorId);
      return;
    }
    const inputNode = $(photos);
    const existing = Array.from(inputNode.files);
    if (existing.length + images.length > 4) {
      errorMessage(new Error("写真は 4 枚まで"), errorId);
    }
    const transfer = new DataTransfer();
    for (const file of existing) transfer.items.add(file);
    for (const file of images.slice(0, Math.max(0, 4 - existing.length))) transfer.items.add(file);
    inputNode.files = transfer.files;
    photosChanged(photos, buttonId);
    if (launch) updateLaunchDraft();
  });
}
$("compose").addEventListener("submit", event => { event.preventDefault(); send(); });
$("photo-button").addEventListener("click", () => $("photos").click());
$("photos").addEventListener("change", () => photosChanged());
$("initial-photo-button").addEventListener("click", () => $("initial-photos").click());
function updateLaunchDraft() {
  $("model").classList.toggle("has-draft", Boolean(promptText($("initial-prompt")).trim() || $("initial-photos").files.length));
}
$("initial-prompt").addEventListener("input", updateLaunchDraft);
$("initial-photos").addEventListener("change", () => {
  photosChanged("initial-photos", "initial-photo-button");
  updateLaunchDraft();
});
$("choose-model").addEventListener("click", () => openModel(false));
$("thread-permission").addEventListener("change", changeThreadPermission);
$("new-thread").addEventListener("click", () => openModel(true));
$("empty-new-thread").addEventListener("click", () => openModel(true));
$("launch-model-button").addEventListener("click", () => $("launch-model").showModal());
$("model").addEventListener("close", () => { if (!$("model").open) $("launch-model").close(); });
$("project").addEventListener("change", async () => {
  const current = picker;
  const project = current.projects.find(row => row.id === $("project").value);
  current.project = project;
  current.modelEdited = false;
  current.loadingOptions = true;
  $("model-submit").disabled = true;
  try {
    const agents = await rpc("phone.options", { cwd: project.cwd, location: project.location });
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
$("effort").addEventListener("change", () => { picker.modelEdited = true; updateLaunchModel(); });
$("older").addEventListener("click", olderTurns);
$("show-diff").addEventListener("click", () => {
  if (state.detail?.thread.cwd) workspace.open("git");
  else showDiff();
});
share = installShare({ rpc, element, button, icon, state, handleError, imagePart });
workspace = installWorkspace({
  rpc, element, button, icon, state, handleError,
  insertReview(route, quote) {
    if (state.route !== route || !state.detail?.canSend) return;
    const prompt = $("prompt");
    const draft = promptText(prompt);
    setPromptText(prompt, draft ? `${draft}\n\n${quote}` : quote);
    prompt.dispatchEvent(new Event("input", { bubbles: true }));
    focusPromptEnd(prompt);
  },
  startFromPull: (place, repository, pull) => {
    const parent = state.sidebar.projects.find(row => row.cwd === place.cwd &&
      JSON.stringify(row.location) === JSON.stringify(place.location)) ||
      { ...place, id: place.cwd, name: place.cwd };
    openModel(true, null, `PR #${pull.number}「${pull.title}」を確認して作業を進めてください。\n${pull.url}`,
      { ...parent, repository });
  },
});
$("interrupt").addEventListener("click", event => act(event.currentTarget, "phone.interrupt", state.target));
$("search").addEventListener("input", () => {
  if (state.sidebar) updateSidebar(state.sidebar, false);
});
$("list").addEventListener("animationend", event => {
  if (event.animationName !== "row-moved") return;
  event.target.removeAttribute("data-moved");
  event.target.style.removeProperty("--row-shift");
});
$("prompt").addEventListener("input", updateComposer);
$("transcript").addEventListener("scroll", () => {
  const scroll = $("transcript");
  state.following = scroll.scrollHeight - scroll.clientHeight - scroll.scrollTop <= 24;
  show("latest", !state.following);
});
$("latest").addEventListener("click", () => { state.following = true; followTranscript(); });

function backToList() {
  if (history.state?.fromList) history.back();
  else {
    history.replaceState(null, "", "/");
    routeToLocation();
  }
}

$("back").addEventListener("click", event => { event.preventDefault(); backToList(); });

if (navigator.standalone || matchMedia("(display-mode: standalone)").matches) {
  for (const conversation of [$("conversation"), $("project-board")]) {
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
}

$("thread-menu").addEventListener("click", async () => {
  if (!state.detail) return;
  const key = state.detail.thread.key;
  const route = state.route;
  const settings = $("thread-settings");
  if (!wide.matches && state.online && state.connected) {
    const menu = $("thread-menu");
    menu.disabled = true;
    try {
      await fetchSidebar(liveRead, () => state.route === route && state.detail?.thread.key === key && state.connected);
      if (state.route !== route || state.detail?.thread.key !== key || !state.connected) return;
    } catch (error) {
      if (state.route !== route || state.detail?.thread.key !== key) return;
      if (error === revoked) {
        handleError(error);
        return;
      }
      if (error !== listLoading) handleError(error);
    } finally {
      menu.disabled = false;
    }
  }
  const { thread } = state.detail;
  $("thread-name").value = thread.title;
  $("thread-read").textContent = effectiveUnread(state.detail) ? "既読にする" : "未読にする";
  $("thread-pin").textContent = effectivePins().some(pin => pin.key === thread.key) ? "ピン解除" : "ピン留め";
  show("thread-pin", Object.hasOwn(thread, "pin"));
  show("thread-pin-up", Boolean(pinNeighbor(-1)));
  show("thread-pin-down", Boolean(pinNeighbor(1)));
  errorMessage(null, "thread-error");
  settings.showModal();
});

async function editThread(method, fields) {
  const current = state.detail.thread;
  const route = state.route;
  if (method === "phone.pinThread" || method === "phone.read") {
    sidebarEdits.push({ method, body: { ...target(current), ...fields } });
    $("thread-settings").close();
    await flushSidebarEdits();
    restartRefresh();
    return;
  }
  $("rename-form").inert = true;
  let updated = false;
  try {
    await rpc(method, { ...target(current), ...fields });
    updated = true;
    const archived = method === "phone.archive";
    if (archived) {
      cache.details = cache.details.filter(detail => detail.thread.key !== current.key);
      saveCache();
    }
    if (state.route !== route) return;
    $("thread-settings").close();
    if (archived) backToList();
  } catch (error) {
    if (state.route === route) handleError(error, updated ? "error" : "thread-error");
  } finally {
    $("rename-form").inert = false;
    if (updated) restartRefresh();
  }
}

$("rename-form").addEventListener("submit", event => {
  event.preventDefault();
  const title = $("thread-name").value.trim();
  if (title) editThread("phone.rename", { title });
});
function effectivePins() {
  const threads = state.sidebar.sections.flatMap(section => section.threads);
  const pins = threads.filter(thread => thread.pin != null).sort(comparePins);
  return applyPinChanges(pins, [...savedPinChanges, ...sidebarEdits.filter(edit => edit.method === "phone.pinThread")], threads);
}

function applyPinChanges(pins, changes, threads) {
  const out = pins.slice();
  for (const { body } of changes) {
    const from = out.findIndex(thread => thread.key === body.key);
    const { action, target, after } = body.pin;
    if (action === "pin" && from < 0) {
      const thread = threads.find(thread => thread.key === body.key);
      if (thread) out.push(thread);
    } else if (action === "unpin" && from >= 0) {
      out.splice(from, 1);
    } else if (action === "relative" && from >= 0) {
      const destination = out.findIndex(thread => thread.key === target);
      if (destination < 0 || destination === from) continue;
      const [thread] = out.splice(from, 1);
      out.splice(destination + Number(after) - Number(from < destination), 0, thread);
    }
  }
  return out;
}

function pinNeighbor(delta) {
  const pins = effectivePins();
  const index = pins.findIndex(thread => thread.key === state.detail?.thread.key);
  return index < 0 ? undefined : pins[index + delta];
}

function effectiveUnread({ thread, observed }) {
  const marker = JSON.stringify(observed);
  return sidebarEdits.reduce((unread, { method, body }) => {
    if (method === "phone.read" && body.key === thread.key && JSON.stringify(body.observed) === marker) {
      return body.unread;
    }
    return unread;
  }, thread.unread);
}

$("thread-read").addEventListener("click", () => {
  editThread("phone.read", { unread: !effectiveUnread(state.detail), observed: state.detail.observed });
});
$("thread-pin").addEventListener("click", () => {
  const pinned = effectivePins().some(pin => pin.key === state.detail.thread.key);
  editThread("phone.pinThread", { pin: { action: pinned ? "unpin" : "pin" } });
});
for (const [id, delta] of [["thread-pin-up", -1], ["thread-pin-down", 1]]) {
  $(id).addEventListener("click", () => {
    const thread = pinNeighbor(delta);
    if (thread) editThread("phone.pinThread", { pin: { action: "relative", target: thread.key, after: delta > 0 } });
  });
}
$("archive").addEventListener("click", async () => {
  const settings = $("thread-settings");
  const confirm = $("archive-confirm");
  const archive = $("archive");
  const current = state.detail?.thread;
  if (!current) return;
  archive.disabled = true;
  errorMessage(null, "thread-error");
  let warnings;
  try {
    ({ warnings } = await rpc("phone.archiveStatus", target(current)));
  } catch (error) {
    if (error === revoked) {
      handleError(error);
      return;
    }
    warnings = ["会話や Git の状態を確認できませんでした"];
  } finally {
    archive.disabled = false;
  }
  if (!settings.open || state.detail?.thread.key !== current.key) return;
  $("archive-warnings").textContent = warnings.join("、");
  show("archive-warnings", warnings.length > 0);
  confirm.returnValue = "";
  confirm.addEventListener("close", () => {
    const action = confirm.returnValue;
    confirm.returnValue = "";
    if (action === "archive" && settings.open && state.detail?.thread.key === current.key) {
      editThread("phone.archive", {});
    }
  }, { once: true });
  confirm.showModal();
});
for (const close of document.querySelectorAll("[data-close]")) {
  close.addEventListener("click", () => close.closest("dialog").close());
}
const locationChanged = () => {
  if ($("startup-progress").hidden && state.route !== location.hash) routeToLocation();
  else syncSettings();
};
wide.addEventListener("change", () => {
  if (state.connected) layoutConversation();
});
window.addEventListener("hashchange", locationChanged);
window.addEventListener("popstate", locationChanged);
document.addEventListener("visibilitychange", restartRefresh);
window.addEventListener("online", () => {
  if (state.connected) restartRefresh();
  else if ($("startup-progress").hidden) start();
});
window.addEventListener("offline", () => setOnline(false));

const compactTitleThreshold = parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--sp-12"));
$("thread-list").addEventListener("scroll", event => {
  document.body.classList.toggle("compact-list-title", event.currentTarget.scrollTop >= compactTitleThreshold);
}, { passive: true });

if (window.visualViewport) {
  const viewport = window.visualViewport;
  const fitViewport = event => {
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
    // A queued scroll event can run before ResizeObserver and clear following.
    if (event?.type === "resize" && state.detail && state.following) followTranscript();
  };
  viewport.addEventListener("resize", fitViewport);
  viewport.addEventListener("scroll", fitViewport);
  fitViewport();
}

// The PC serves the same app over HTTPS when Tailscale provides a certificate.
// Move there only after this phone has reached it, and carry the pairing over.
async function moveToHttps() {
  if (location.protocol !== "http:" || /^(localhost|127\.|\[::1\])/.test(location.hostname)) return false;
  const ask = async body => (await request("/phone/secure", {
    headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  }, 4000)).data;
  try {
    const origin = (await ask({}))?.origin;
    if (!origin) return false;
    await fetch(origin + "/webapp/icon-192.png", {
      mode: "no-cors", cache: "no-store", credentials: "omit", signal: AbortSignal.timeout(4000),
    });
    if (promptText($("prompt")).trim() || $("photos").files.length || state.outbox.length || document.querySelector("dialog[open]")) return false;
    const route = new URLSearchParams(location.hash.slice(1));
    if (!route.has("k")) {
      const { code } = await ask({ move: true });
      if (code) route.set("k", code);
    }
    location.replace(origin + (String(route) ? "/#" + route : "/"));
    return true;
  } catch {
    return false;
  }
}

export async function start() {
  observeGalleries($("turns"));
  // The keyboard, composer and late images can move the bottom between replies.
  const followResize = new ResizeObserver(() => {
    if (state.detail && state.following) followTranscript();
  });
  followResize.observe($("transcript"));
  followResize.observe($("turns"));
  observeMotion(document.body, true);
  new MutationObserver(records => {
    for (const record of records) {
      for (const node of record.removedNodes) observeMotion(node, false);
      for (const node of record.addedNodes) observeMotion(node, true);
    }
    if (!state.visibleTimes.size) clearTimeout(state.elapsedTimer);
  }).observe(document.body, { childList: true, subtree: true });
  state.connectionSince = Date.now();
  setOnline(false);
  const code = new URLSearchParams(location.hash.slice(1)).get("k");
  const moving = moveToHttps();
  // A pairing code works once, so use it at the address that stays.
  if (code && await moving) return;
  try {
    if (code) await pair(code);
    else if (restoreCache()) show("startup-progress", false);
    else await connect();
  } catch (error) {
    showPair();
    if (code || error !== revoked) errorMessage(error);
  }
}

// The entry module can still show a recovery message if the startup script failed to load.
window.addEventListener("DOMContentLoaded", () => {
  if (typeof appearance !== "undefined") return;
  showPair();
  errorMessage(new Error("ウェブアプリを開けません。ページを開き直してください"));
}, { once: true });
