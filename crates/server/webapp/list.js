import { $, arrange, button, chevron, element, icon, iconButton, setText, setThreadStatus, show } from "./dom.js";
import { cache, providerName, providers, saveCache, state, threadStatusName, wide } from "./session.js";
import { RpcRejection, handleError, liveRead, listLoading, readChanges, rpc, setOnline, unreachable } from "./connection.js";
import { agentProjectId, openProjectLaunch, renderProjectBoard, showProjectError } from "./project.js";
import { openThread, restartRefresh, routeToLocation } from "./route.js";

export function threadHash(thread) {
  const route = new URLSearchParams({ thread: thread.key });
  if (thread.threadId) route.set("id", thread.threadId);
  return "#" + route;
}

export const sidebarThreads = () => state.sidebar.sections.flatMap(section => section.threads);

let sidebarRequest = 0;
let appliedSidebarRequest = 0;

export async function fetchSidebar(read, isCurrent = () => true, project = null) {
  const request = ++sidebarRequest;
  const lastSavedPin = savedPinChanges.at(-1);
  const reply = await readChanges(read, "phone.list", { ...(project && { project }), open: [...state.opened] });
  if (request <= appliedSidebarRequest || !isCurrent()) return false;
  appliedSidebarRequest = request;
  const coveredPins = savedPinChanges.indexOf(lastSavedPin) + 1;
  savedPinChanges.splice(0, coveredPins);
  if (project && !Array.isArray(reply)) {
    const { projectBoard, projectBoardError, ...sidebar } = reply;
    updateSidebar(sidebar);
    if (projectBoard) renderProjectBoard(projectBoard);
    else if (projectBoardError) showProjectError(projectBoardError);
  } else {
    updateSidebar(reply);
  }
  return true;
}

export function forgetSidebar() {
  state.sidebar = null;
  sidebarEdits.length = 0;
  savedPinChanges.length = 0;
  appliedSidebarRequest = sidebarRequest;
  state.collapsed.clear();
  state.opened.clear();
  state.openThreads.clear();
  $("list").replaceChildren();
  badge(0);
}

// Pin and read changes made offline are sent in order after the connection returns.
const sidebarEdits = [];
const savedPinChanges = [];
let sendingSidebarEdits = false;

export function queueSidebarEdit(method, body) {
  sidebarEdits.push({ method, body });
  return flushSidebarEdits();
}

export async function flushSidebarEdits() {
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

const comparePins = (a, b) => a.pin - b.pin || (a.key < b.key ? -1 : a.key > b.key ? 1 : 0);

export function effectivePins() {
  const threads = sidebarThreads();
  const pins = threads.filter(thread => thread.pin != null).sort(comparePins);
  const changes = [...savedPinChanges, ...sidebarEdits.filter(edit => edit.method === "phone.pinThread")];
  for (const { body } of changes) {
    const from = pins.findIndex(thread => thread.key === body.key);
    const { action, target, after } = body.pin;
    if (action === "pin" && from < 0) {
      const thread = threads.find(thread => thread.key === body.key);
      if (thread) pins.push(thread);
    } else if (action === "unpin" && from >= 0) {
      pins.splice(from, 1);
    } else if (action === "relative" && from >= 0) {
      const destination = pins.findIndex(thread => thread.key === target);
      if (destination < 0 || destination === from) continue;
      const [thread] = pins.splice(from, 1);
      pins.splice(destination + Number(after) - Number(from < destination), 0, thread);
    }
  }
  return pins;
}

export function effectiveUnread({ thread, observed }) {
  const marker = JSON.stringify(observed);
  return sidebarEdits.reduce((unread, { method, body }) => {
    if (method === "phone.read" && body.key === thread.key && JSON.stringify(body.observed) === marker) {
      return body.unread;
    }
    return unread;
  }, thread.unread);
}

function badge(count) {
  const result = count ? navigator.setAppBadge?.(count) : navigator.clearAppBadge?.();
  result?.catch(() => {});
}

// A standalone server returns its owned project list in the native phone format.
function sidebarFromProjects(projects) {
  const sidebar = {
    sections: projects.map(project => ({ ...project, threads: project.threads.map(thread => ({
      ...thread, agent: providerName(thread.provider),
      subtitle: "", depth: 0,
    })) })),
    projects: projects.filter(project => project.cwd).map(({ id, name, cwd, location }) => ({ id, name, cwd, location })),
  };
  const pinned = sidebar.sections.flatMap(section => section.threads)
    .filter(thread => thread.pin != null).sort(comparePins);
  if (!pinned.length || sidebar.sections.some(section => section.id === "host-pins")) return sidebar;
  return {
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

export function updateSidebar(sidebar, persist = true) {
  if (Array.isArray(sidebar)) sidebar = sidebarFromProjects(sidebar);
  const previous = state.sidebar;
  state.sidebar = sidebar;
  const query = $("search").value.trim().toLocaleLowerCase();
  if (sidebar === previous && query === state.renderedQuery) return updateListActions();
  const serialized = JSON.stringify(sidebar);
  badge(new Set(sidebarThreads().filter(thread => thread.unread).map(thread => thread.key)).size);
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

export function markCurrent() {
  for (const link of $("list").querySelectorAll("a.thread")) {
    if (state.target && link.dataset.thread === state.target.key) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
}

export function updateListActions() {
  const hasThreads = state.sidebar.sections.some(section => section.threads.length || section.collapsed || agentProjectId(section));
  const canLaunch = state.sidebar.projects.length > 0;
  const listVisible = !state.project && !state.target || wide.matches;
  show("empty-list", !hasThreads);
  show("empty-new-thread", canLaunch);
  show("search-bar", hasThreads);
  show("open-settings", listVisible);
  show("new-thread", !state.project && listVisible && canLaunch && hasThreads);
}

function visibleSections(sections, query) {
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
  if (!query) return sections;
  const matches = text => text.toLocaleLowerCase().includes(query);
  const groupMatches = new Set(sections.filter(section => matches(section.name)).map(section => section.id));
  const filtered = sections.map(section => ({
    ...section,
    threads: groupMatches.has(section.id) || groupMatches.has(section.group) ? section.threads :
      section.threads.filter(thread => [thread.title, thread.agent, thread.subtitle].some(matches)),
  }));
  const groupsWithMatches = new Set(filtered.filter(section => section.threads.length || groupMatches.has(section.id))
    .map(section => section.group).filter(Boolean));
  return filtered.filter(section => section.threads.length || groupMatches.has(section.id) ||
    groupMatches.has(section.group) || groupsWithMatches.has(section.id));
}

// Sections closed on the desktop arrive without rows until this device asks for them.
const sectionOpen = section => !state.collapsed.has(section.id) && (!section.collapsed || state.opened.has(section.id));

function toggleSection(id) {
  const section = state.sidebar.sections.find(section => section.id === id);
  if (!section) return;
  if (sectionOpen(section)) state.collapsed.add(id);
  else {
    state.collapsed.delete(id);
    if (section.collapsed) {
      state.opened.add(id);
      cache.opened = [...state.opened];
      saveCache();
      restartRefresh();
    }
  }
  drawSidebar(state.sidebar.sections, state.renderedQuery);
}

const childrenOpen = thread => state.openThreads.get(thread.key) ?? thread.childrenOpen;

// The sidebar always carries every child, so a phone can open what the desktop keeps closed.
function openRows(threads) {
  let closed = Infinity;
  return threads.filter(thread => {
    if (thread.depth > closed) return false;
    closed = thread.childrenOpen === undefined || childrenOpen(thread) ? Infinity : thread.depth;
    return true;
  });
}

let threadOrder = "";

function drawSidebar(sections, query) {
  const list = $("list");
  const visible = visibleSections(sections, query)
    .map(section => query ? section : { ...section, threads: openRows(section.threads) });
  const order = JSON.stringify(visible.map(section => [section.id, section.threads.map(thread => thread.key)]));
  const oldPositions = new Map();
  if (order !== threadOrder && !document.hidden && matchMedia("(prefers-reduced-motion: no-preference)").matches) {
    const viewport = $("thread-list").getBoundingClientRect();
    for (const link of list.querySelectorAll(".thread")) {
      const rect = link.getBoundingClientRect();
      if (rect.top < viewport.bottom && rect.bottom > viewport.top) oldPositions.set(link.dataset.thread, rect.top);
    }
  }
  threadOrder = order;
  const groupIds = new Set(visible.map(section => section.group).filter(Boolean));
  const old = new Map(Array.from(list.children, node => [node.dataset.section, node]));
  arrange(list, visible.map(section => {
    const hasChildren = groupIds.has(section.id);
    const expanded = Boolean(query) || sectionOpen(section);
    const node = sidebarSection(old.get(section.id), section, hasChildren);
    node.hidden = Boolean(section.group && !query && state.collapsed.has(section.group));
    node.querySelector(".project-toggle")?.setAttribute("aria-expanded", String(expanded));
    const group = node.querySelector(".thread-group-shell");
    if (group) { group.hidden = !expanded; group.inert = !expanded; }
    const unread = node.querySelector(".unread-count");
    if (unread) unread.hidden = expanded && (hasChildren || section.threads.length > 0);
    return node;
  }));
  if (!oldPositions.size) return;
  const shifts = Array.from(list.querySelectorAll(".thread"), link => {
    const from = oldPositions.get(link.dataset.thread);
    return [link, from === undefined ? 0 : from - link.getBoundingClientRect().top];
  }).filter(([link, shift]) => shift && !link.closest("[hidden]"));
  for (const [link, shift] of shifts) {
    link.style.setProperty("--row-shift", `${shift}px`);
    link.setAttribute("data-moved", "");
  }
}

function sidebarSection(existing, section, hasChildren) {
  const node = existing || element("section");
  node.dataset.section = section.id;
  node.className = hasChildren ? "project workspace" : section.group ? "project project-section" : "project";
  if (section.group) node.dataset.group = section.group;
  else delete node.dataset.group;
  const total = hasChildren ? 0 : section.threads.filter(thread => !thread.depth).length;
  const heading = JSON.stringify([section.name, section.unreadCount, total, hasChildren, section.threads.length > 0 || section.collapsed, section.group]);
  if (node.dataset.heading !== heading) {
    node.dataset.heading = heading;
    node.querySelector(":scope > .project-heading")?.remove();
    if (section.name) node.prepend(sectionHeading(section, hasChildren, total));
  }
  let shell = node.querySelector(":scope > .thread-group-shell");
  if (!section.threads.length && !section.collapsed) {
    shell?.remove();
    return node;
  }
  if (!shell) {
    shell = element("div", null, "thread-group-shell");
    const clip = element("div", null, "disclosure-content");
    const group = element("ul", null, "thread-group");
    group.setAttribute("role", "list");
    clip.append(group);
    shell.append(clip);
    node.append(shell);
  }
  const group = shell.querySelector(".thread-group");
  const rows = new Map(Array.from(group.children, item => [item.dataset.key, item]));
  const threads = section.threads.map(thread => threadRow(rows.get(thread.key), thread, rows.size > 0));
  if (section.collapsed) threads.push(element("li", state.online ? "読み込み中" : "PC と切断中", "section-loading muted"));
  arrange(group, threads);
  return node;
}

function sectionHeading(section, hasChildren, total) {
  const header = element("div", null, "project-heading");
  const heading = element(section.group ? "h3" : "h2");
  const unread = section.unreadCount > 0 && element("span", section.unreadCount, "unread-count");
  if (hasChildren || section.threads.length || section.collapsed) {
    const toggle = button(null, () => toggleSection(section.id), "project-toggle quiet");
    toggle.append(chevron(), element("span", section.name, "section-name"));
    if (unread) toggle.append(unread);
    if (total) {
      const count = element("span", total, "project-count");
      count.setAttribute("aria-hidden", "true");
      toggle.append(count);
    }
    heading.append(toggle);
    header.append(heading);
  } else {
    heading.textContent = section.name;
    header.append(heading);
    if (unread) header.append(unread);
  }
  const project = agentProjectId(section);
  if (project) {
    header.append(button("状況", () => {
      history.pushState({ fromList: true }, "", "#" + new URLSearchParams({ project }));
      routeToLocation();
    }, "quiet"), iconButton("plus", "新規スレッド", () => openProjectLaunch(project)));
  }
  return header;
}

function threadRow(existing, thread, entering) {
  const item = existing || element("li", null, "thread-entry");
  const open = childrenOpen(thread);
  const content = JSON.stringify([thread, open]);
  if (item.dataset.content === content) return item;
  item.dataset.content = content;
  if (!existing) {
    item.dataset.key = thread.key;
    item.toggleAttribute("data-enter", entering);
    const link = element("a", null, "thread");
    link.dataset.thread = thread.key;
    link.addEventListener("click", event => {
      if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      event.preventDefault();
      openThread(link.hash);
    });
    const mark = element("span", null, "provider-mark");
    if (Object.hasOwn(providers, thread.provider)) {
      mark.title = providerName(thread.provider);
      mark.append(icon("provider-" + thread.provider));
    }
    link.append(element("span", null, "unread-badge"), mark, element("span", null, "thread-title"));
    const row = element("div", null, "thread-entry-content");
    row.append(link);
    item.append(row);
  }
  let toggle = item.querySelector(".children-toggle");
  if (thread.childrenOpen === undefined) toggle?.remove();
  else {
    if (!toggle) {
      toggle = iconButton("chevron-right", "", () => {
        state.openThreads.set(item.dataset.key, toggle.getAttribute("aria-expanded") !== "true");
        drawSidebar(state.sidebar.sections, state.renderedQuery);
      }, "children-toggle");
      item.querySelector(".thread-entry-content").append(toggle);
    }
    toggle.title = open ? "子スレッドを閉じる" : "子スレッドを開く";
    toggle.setAttribute("aria-label", toggle.title);
    toggle.setAttribute("aria-expanded", String(open));
  }
  const link = item.querySelector(".thread");
  link.href = threadHash(thread);
  link.classList.toggle("unread", Boolean(thread.unread));
  link.style.setProperty("--depth", Math.min(thread.depth, 3));
  link.toggleAttribute("data-child", thread.depth > 0);
  link.querySelector(".unread-badge").replaceChildren(...(thread.unread ? [element("span", "未読", "sr-only")] : []));
  setText(link.querySelector(".thread-title"), thread.title);
  trailingStatus(link, thread);
  let subtitle = link.querySelector(".thread-subtitle");
  if (!thread.subtitle) subtitle?.remove();
  else {
    if (!subtitle) link.append(subtitle = element("span", null, "thread-subtitle"));
    setText(subtitle, thread.subtitle);
  }
  return item;
}

function trailingStatus(link, thread) {
  const name = threadStatusName(thread);
  const kind = thread.sleeping || thread.status === "completed" ? "ago" : thread.status === "running" ? "elapsed" : "state";
  const text = kind === "elapsed" ? thread.elapsed || name : kind === "ago" ? thread.sleeping || thread.completedAgo : name;
  let label = link.querySelector(".thread-trailing");
  if (label && (!text || !label.classList.contains(kind))) {
    label.remove();
    label = null;
  }
  if (!text) return;
  if (!label) {
    label = element("span", null, `thread-trailing ${kind}`);
    link.querySelector(".thread-title").after(label);
  }
  if (kind === "state") {
    setThreadStatus(label, thread.status, text);
    label.title = [text, thread.statusHint].filter(Boolean).join(" · ");
  } else {
    setText(label, text);
    if (kind === "elapsed" && thread.elapsed) label.setAttribute("aria-label", `${name} ${thread.elapsed}`);
  }
}

$("search").addEventListener("input", () => {
  if (state.sidebar) updateSidebar(state.sidebar, false);
});
$("list").addEventListener("animationend", event => {
  if (event.animationName !== "row-moved") return;
  event.target.removeAttribute("data-moved");
  event.target.style.removeProperty("--row-shift");
});
$("thread-list").addEventListener("scroll", event => {
  document.body.toggleAttribute("data-list-scrolled", event.currentTarget.scrollTop > 0);
}, { passive: true });
