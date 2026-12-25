import { $, errorMessage, setText, show } from "./dom.js";
import { cache, saveCache, state, target, wide } from "./session.js";
import { handleError, listLoading, liveRead, revoked, rpc } from "./connection.js";
import { effectivePins, effectiveUnread, fetchSidebar, queueSidebarEdit } from "./list.js";
import { showDiff } from "./diff.js";
import { backToList, restartRefresh } from "./route.js";
import { openWorkspace } from "./views.js";

const menu = $("thread-settings");

function pinNeighbor(delta) {
  const pins = effectivePins();
  const index = pins.findIndex(thread => thread.key === state.detail?.thread.key);
  return index < 0 ? undefined : pins[index + delta];
}

function drawMenu() {
  const { detail } = state;
  const { thread } = detail;
  const unread = effectiveUnread(detail);
  const pinned = effectivePins().some(pin => pin.key === thread.key);
  setText($("thread-settings-title"), thread.title);
  setText($("thread-read").querySelector("span"), unread ? "既読にする" : "未読にする");
  $("thread-read").querySelector("use").setAttribute("href", unread ? "#icon-eye" : "#icon-eye-off");
  setText($("thread-pin").querySelector("span"), pinned ? "ピン解除" : "ピン留め");
  show("open-workspace", Boolean(thread.cwd));
  for (const id of ["thread-rename", "thread-read", "archive"]) show(id, !detail.archived);
  show("thread-pin", !detail.archived && Object.hasOwn(thread, "pin"));
  show("thread-pin-order", !detail.archived && pinned);
  $("thread-pin-up").disabled = !pinNeighbor(-1);
  $("thread-pin-down").disabled = !pinNeighbor(1);
}

function showRename(renaming) {
  show("rename-form", renaming);
  show("thread-actions", !renaming);
  if (!renaming) return;
  $("thread-name").value = state.detail.thread.title;
  $("thread-name").focus();
  $("thread-name").select();
}

async function openMenu() {
  if (!state.detail) return;
  const { key } = state.detail.thread;
  const { route } = state;
  errorMessage(null, "thread-error");
  showRename(false);
  drawMenu();
  menu.showModal();
  if (wide.matches || !state.online || !state.connected) return;
  // The phone hides the list during a conversation, so the pin order may be old.
  const current = () => state.route === route && state.detail?.thread.key === key && state.connected;
  try {
    if (await fetchSidebar(liveRead, current) && menu.open) drawMenu();
  } catch (error) {
    if (current() && error !== listLoading) handleError(error, "thread-error");
  }
}

async function editThread(method, fields) {
  const current = state.detail.thread;
  const { route } = state;
  if (method === "phone.pinThread" || method === "phone.read") {
    menu.close();
    await queueSidebarEdit(method, { ...target(current), ...fields });
    restartRefresh();
    return;
  }
  $("rename-form").inert = $("thread-actions").inert = true;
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
    menu.close();
    if (archived) backToList();
  } catch (error) {
    if (state.route === route) handleError(error, updated ? "error" : "thread-error");
  } finally {
    $("rename-form").inert = $("thread-actions").inert = false;
    if (updated) restartRefresh();
  }
}

async function confirmArchive() {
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
  if (!menu.open || state.detail?.thread.key !== current.key) return;
  $("archive-warnings").textContent = warnings.join("、");
  show("archive-warnings", warnings.length > 0);
  confirm.returnValue = "";
  confirm.addEventListener("close", () => {
    const action = confirm.returnValue;
    confirm.returnValue = "";
    if (action === "archive" && menu.open && state.detail?.thread.key === current.key) {
      editThread("phone.archive", {});
    }
  }, { once: true });
  confirm.showModal();
}

$("thread-menu").addEventListener("click", openMenu);
$("show-diff").addEventListener("click", () => {
  menu.close();
  if (state.detail?.thread.cwd) openWorkspace("git");
  else showDiff();
});
$("open-workspace").addEventListener("click", () => { menu.close(); openWorkspace(); });
$("thread-rename").addEventListener("click", () => showRename(true));
$("rename-cancel").addEventListener("click", () => showRename(false));
$("rename-form").addEventListener("submit", event => {
  event.preventDefault();
  const title = $("thread-name").value.trim();
  if (title) editThread("phone.rename", { title });
});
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
$("archive").addEventListener("click", confirmArchive);
