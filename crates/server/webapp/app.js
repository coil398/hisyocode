import { $, errorMessage, show, statusLabel } from "./dom.js";
import { clearCache, loadCache, cache, state } from "./session.js";
import { watchMotion } from "./motion.js";
import { listLoading, request, resetConnection, revoked, rpc, setOnline, unreachable } from "./connection.js";
import { observeGalleries } from "./images.js";
import { fetchSidebar, forgetSidebar, updateSidebar } from "./list.js";
import { setPromptText } from "./composer.js";
import { followTranscript, resetTranscriptScroll } from "./conversation.js";
import { clearOutbox } from "./outbox.js";
import { turnOptions } from "./launch.js";
import { heading, restartRefresh, routeToLocation } from "./route.js";
import { moveToHttps } from "./secure.js";
import "./sheet.js";
import "./thread-menu.js";

export function showPair() {
  state.connected = false;
  Object.assign(state, { detail: null, earlier: [], route: "", target: null, project: null, marked: null, following: true });
  resetTranscriptScroll();
  state.revision += 1;
  clearTimeout(state.timer);
  state.drafts.clear();
  clearOutbox();
  turnOptions.clear();
  forgetSidebar();
  clearCache();
  resetConnection();
  for (const id of ["turns", "approvals", "pending", "queue", "diff-files", "project-board"]) $(id).replaceChildren();
  if (history.state?.settings) history.replaceState(null, "", "/");
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  setPromptText($("prompt"), "");
  $("photos").value = "";
  heading("hisyocode");
  for (const id of ["back", "thread-list", "thread-status", "conversation", "project-board", "open-settings",
    "thread-menu", "new-thread", "startup-progress"]) show(id, false);
  show("logo", true);
  show("pair", true);
}

function showStartup() {
  errorMessage(null);
  state.connectionSince = Date.now();
  setOnline(false);
  statusLabel($("startup-label"), "接続中", false);
  show("startup-progress", true);
}

async function pair(code) {
  if (!/^[A-Za-z0-9_-]{16,256}$/.test(code)) throw unreachable;
  const name = /iPhone|iPod/.test(navigator.userAgent) ? "iPhone" : "ブラウザー";
  showStartup();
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
  showStartup();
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
  if (!loadCache()) return false;
  state.opened = new Set(cache.opened);
  state.connected = true;
  state.connectionSince = Date.now();
  setOnline(false);
  updateSidebar(cache.sidebar, false);
  routeToLocation();
  return true;
}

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
window.addEventListener("online", () => {
  if (state.connected) restartRefresh();
  else if ($("startup-progress").hidden) start();
});
window.addEventListener("offline", () => setOnline(false));
// A queued scroll event can run before ResizeObserver and clear following.
window.visualViewport?.addEventListener("resize", () => {
  if (window.visualViewport.scale === 1 && state.detail && state.following) followTranscript();
});

let started = false;
export async function start() {
  if (!started) {
    started = true;
    observeGalleries($("turns"));
    watchMotion();
  }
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
