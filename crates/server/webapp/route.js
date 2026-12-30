import { $, element, errorMessage, setText, show } from "./dom.js";
import { cache, isActive, state, target, wide } from "./session.js";
import { closeImage } from "./images.js";
import { drawUnread, handleError, isBusy, liveRead, listLoading, readChanges, rpc, setOnline, unreachable } from "./connection.js";
import { fetchSidebar, flushSidebarEdits, markCurrent, sidebarThreads, updateListActions } from "./list.js";
import { agentProjectId } from "./project.js";
import { applyDetail, followTranscript, resetTranscriptScroll } from "./conversation.js";
import { photosChanged, promptText, setPromptText } from "./composer.js";
import { openShare, syncSettings } from "./views.js";

export function heading(title, subtitle = "") {
  setText($("title"), title);
  setText($("context"), subtitle);
  show("context", Boolean(subtitle));
  const windowTitle = title === "hisyocode" ? title : title + " · hisyocode";
  if (document.title !== windowTitle) document.title = windowTitle;
}

export function openThread(hash) {
  history.pushState({ fromList: true }, "", hash);
  routeToLocation();
}

export function backToList() {
  if (history.state?.fromList) history.back();
  else {
    history.replaceState(null, "", "/");
    routeToLocation();
  }
}

export function layoutConversation() {
  show("thread-list", !state.target && !state.project || wide.matches);
  show("conversation", !state.project && (Boolean(state.target) || wide.matches));
  updateListActions();
}

function clearConversation() {
  setPromptText($("prompt"), state.drafts.get(state.route) || "");
  $("photos").value = "";
  photosChanged();
  resetTranscriptScroll();
  followTranscript();
  for (const id of ["turns", "approvals", "pending", "outbox", "queue", "phone-progress"]) {
    $(id).replaceChildren();
    delete $(id).dataset.content;
  }
  for (const id of ["phone-progress", "activity", "latest", "compose", "older"]) show(id, false);
}

const listRefreshMs = 1200;
let routed = false;

export function routeToLocation({ freshList = false } = {}) {
  closeImage();
  if (!state.connected) return;
  // The first page appears in place. Later ones slide.
  document.body.toggleAttribute("data-navigated", routed);
  routed = true;
  if (state.target && state.route) state.drafts.set(state.route, promptText($("prompt")));
  const params = new URLSearchParams(location.hash.slice(1));
  const project = params.get("project");
  const key = params.get("thread");
  const threadId = params.get("id");
  const thread = sidebarThreads()
    .find(row => (threadId && row.threadId === threadId) || (key && row.key === key));
  state.route = location.hash;
  if (project && state.project !== project) {
    $("project-board").replaceChildren(element("p", "読み込み中", "muted"));
    delete $("project-board").dataset.content;
  }
  state.project = project;
  state.target = thread ? target(thread) : (key || threadId ? { key: key || "", threadId } : null);
  state.detail = null;
  state.earlier = [];
  state.marked = null;
  state.following = true;
  resetTranscriptScroll();
  // The conversation stays drawn while it slides away, until the next one replaces it.
  if (state.target || wide.matches) clearConversation();
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  layoutConversation();
  show("project-board", Boolean(project));
  show("back", Boolean(state.target || project));
  show("logo", false);
  show("thread-status", false);
  show("thread-menu", false);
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
  else drawUnread("読み込み中", true);
  if (freshList && !state.target && !project) {
    // connect already fetched the list. Keep queued edits immediate.
    clearTimeout(state.timer);
    if (!document.hidden) {
      flushSidebarEdits();
      state.timer = setTimeout(refresh, listRefreshMs);
    }
  } else restartRefresh();
  if (location.hash === "#share") openShare();
}

let refreshingRevision;
let busySince = 0;
let refreshError = null;

// A busy PC keeps the last screen. Only a long wait is worth a message, and the next reply takes it away.
function refreshFailed(error) {
  if (isBusy(error)) {
    busySince ||= Date.now();
    if (Date.now() - busySince < 30000) return;
  }
  refreshError = error.message;
  handleError(error);
}

function refreshed() {
  busySince = 0;
  const shown = $("error").textContent;
  if (!$("error").hidden && (shown === unreachable.message || shown === refreshError)) errorMessage(null);
  refreshError = null;
}

export function restartRefresh() {
  state.revision += 1;
  clearTimeout(state.timer);
  if (state.connected && document.visibilityState === "visible") refresh();
}

// The PC can accept prompts while its history reader is still replaying a long thread.
async function readConversation(selected, revision) {
  let pending = true;
  const current = () => pending && revision === state.revision && state.connected;
  let timer;
  async function checkConnection() {
    if (!current()) return;
    let reached = false;
    try {
      await rpc("phone.status");
      reached = true;
      if (!current()) return;
      setOnline(true);
      const header = await rpc("phone.detail", { ...selected, web: true, before: 0 });
      if (!current()) return;
      const cached = state.detail;
      applyDetail(cached ? { ...header, turns: cached.turns, totalTurns: cached.totalTurns } : header, false);
      if (!cached?.turns.length) {
        $("turns").replaceChildren(element("p", "会話を読み込み中", "loading muted shimmer"));
      }
    } catch (error) {
      if (current() && !(reached && error === unreachable)) handleError(error);
    } finally {
      if (current()) timer = setTimeout(checkConnection, 4000);
    }
  }
  timer = setTimeout(checkConnection, state.online ? 1000 : 0);
  try {
    // A restored screen has no live reply yet. Let the first read finish over HTTP.
    return await readChanges(state.marked == null ? rpc : liveRead, "phone.detail", { ...selected, web: true });
  } catch (error) {
    if (error !== unreachable || !current()) throw error;
    // WebKit cancels outstanding reads during navigation. Only probe again
    // if this page is still being displayed.
    clearTimeout(timer);
    await new Promise(resolve => requestAnimationFrame(resolve));
    await checkConnection();
    return null;
  } finally {
    pending = false;
    clearTimeout(timer);
  }
}

async function refresh() {
  const revision = state.revision;
  const selected = state.target;
  if (refreshingRevision === revision) return;
  refreshingRevision = revision;
  let delay = 2000;
  try {
    if (selected) {
      const detail = await readConversation(selected, revision);
      if (revision !== state.revision || !detail) return;
      setOnline(true);
      $("turns").querySelector(":scope > .loading")?.remove();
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
    refreshed();
  } catch (error) {
    if (revision === state.revision) {
      if (error === unreachable) setOnline(false);
      else if (error !== listLoading) refreshFailed(error);
    }
  } finally {
    if (refreshingRevision === revision) refreshingRevision = undefined;
    if (revision === state.revision && state.connected && document.visibilityState === "visible") {
      state.timer = setTimeout(refresh, delay);
    }
  }
}

export async function act(control, method, fields) {
  if (control.disabled) return;
  control.disabled = true;
  try {
    await rpc(method, fields);
    errorMessage(null);
    restartRefresh();
  } catch (error) {
    handleError(error);
  } finally {
    control.disabled = false;
  }
}

$("back").addEventListener("click", event => { event.preventDefault(); backToList(); });
wide.addEventListener("change", () => {
  if (!state.connected) return;
  if (wide.matches && !state.target) clearConversation();
  layoutConversation();
});

const locationChanged = () => {
  if ($("startup-progress").hidden && state.route !== location.hash) routeToLocation();
  else syncSettings();
};
window.addEventListener("hashchange", locationChanged);
window.addEventListener("popstate", locationChanged);
document.addEventListener("visibilitychange", restartRefresh);

// Safari already returns on an edge swipe. A home screen app has to do it itself.
if (navigator.standalone || matchMedia("(display-mode: standalone)").matches) {
  for (const screen of [$("conversation"), $("project-board")]) {
    let edgeStart;
    screen.addEventListener("touchstart", event => {
      const touch = event.touches[0];
      edgeStart = event.touches.length === 1 && touch.clientX <= 24 ? touch : null;
    }, { passive: true });
    screen.addEventListener("touchcancel", () => { edgeStart = null; });
    screen.addEventListener("touchend", event => {
      const touch = event.changedTouches[0];
      if (edgeStart && event.touches.length === 0 && touch.identifier === edgeStart.identifier) {
        const distance = touch.clientX - edgeStart.clientX;
        if (distance > 64 && distance > 2 * Math.abs(touch.clientY - edgeStart.clientY)) backToList();
      }
      edgeStart = null;
    }, { passive: true });
  }
}
