import { $, element, icon, renderValue, setThreadStatus, show, statusLabel, syncPick } from "./dom.js";
import { cacheDetail, isActive, plainModel, providerName, state, target, threadStatusName } from "./session.js";
import { clock } from "./motion.js";
import { handleError, isBusy, rpc, unreachable } from "./connection.js";
import { sidebarThreads } from "./list.js";
import { drawApprovals, drawQueue } from "./approvals.js";
import { drawTurns } from "./turns.js";
import { settleOutbox } from "./outbox.js";
import { updateComposer } from "./composer.js";
import { heading, restartRefresh } from "./route.js";

// Long turns arrive in fixed parts, so position in the conversation is the turn and its part.
const compareTurns = (a, b) => a.index - b.index || (a.part || 0) - (b.part || 0);

export function applyDetail(detail, fresh = true) {
  const previous = state.detail;
  const changed = previous !== detail && (!previous || JSON.stringify(previous) !== JSON.stringify(detail));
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
  heading(detail.thread.title, [providerName(detail.thread.provider), !detail.canSend && plainModel(detail.model)]
    .filter(Boolean).join(" · "));
  const mirror = sidebarThreads()
    .find(row => row.key === detail.thread.key && row.status === detail.thread.status);
  const statusText = threadStatusName(mirror || detail.thread);
  setThreadStatus($("thread-status"), detail.thread.status, statusText);
  show("thread-status", Boolean(statusText));
  show("thread-menu", true);
  show("compose", !detail.archived && (detail.canSend || detail.canInterrupt));
  show("prompt", detail.canSend);
  show("photo-button", detail.supportsImages);
  show("choose-model", detail.canSend && detail.thread.provider !== "sakana");
  const permissions = detail.permissions || [];
  show("thread-permission-label", permissions.length > 1);
  renderValue("thread-permission", [detail.thread.key, permissions, detail.permissionLabels, detail.permissionMode], select => {
    select.replaceChildren(...permissions.map(mode =>
      new Option(detail.permissionLabels?.[mode] || mode, mode, false, mode === detail.permissionMode)));
    syncPick(select);
  });
  updateComposer();
  if (changed) drawTurns();
  drawActivity(detail);
  drawProgress(detail);
  renderValue("approvals", detail.approvals, drawApprovals);
  renderValue("pending", detail.approvals, container => drawApprovals(container, true));
  settleOutbox();
  const queue = detail.queue.filter(row => !state.outbox.some(item => item.id === row.id));
  renderValue("queue", [queue, detail.canSendNow, detail.canSendDuringTurn, detail.canInterrupt, detail.thread.status],
    container => drawQueue(container, queue));
  followTranscript();
  if (!fresh) return;
  if (changed) cacheDetail(detail);
  markRead(detail);
  loadOlder();
}

function markRead(detail) {
  const observed = JSON.stringify(detail.observed);
  if (state.marked === observed) return;
  state.marked = observed;
  if (!detail.thread.unread) return;
  const route = state.route;
  rpc("phone.read", { ...state.target, observed: detail.observed }).catch(error => {
    if (state.route !== route) return;
    state.marked = null;
    if (!isBusy(error)) handleError(error);
  });
}

function drawActivity(detail) {
  const active = ["starting", "running"].includes(detail.thread.status) && !$("turns").querySelector(".work.is-running");
  const activity = detail.thread.status === "running" ? detail.turns.at(-1)?.activity : null;
  const text = activity?.text || (detail.thread.status === "starting" ? threadStatusName(detail.thread) : "考え中");
  showActivity(active ? text : null);
}

function showActivity(text) {
  statusLabel($("activity-label"), text || "", Boolean(text));
  show("activity", Boolean(text));
}

function drawProgress(detail) {
  const progress = detail.progress;
  const limits = detail.limits || [];
  renderValue("phone-progress", [progress, limits, detail.sleeping], bar => {
    bar.replaceChildren();
    if (progress && isActive(progress.phase)) {
      // The turn clock keeps running while the agent sleeps, so show only the pause.
      if (detail.sleeping) bar.append(element("span", detail.sleeping));
      else if (progress.startedAtMs != null) {
        const elapsed = element("span", clock(progress.startedAtMs));
        elapsed.dataset.started = progress.startedAtMs;
        elapsed.setAttribute("aria-label", "経過時間");
        bar.append(elapsed);
      }
      const summary = [];
      if (progress.approvalCount) summary.push(`承認待ち ${progress.approvalCount} 件`);
      if (progress.commands) summary.push(`コマンド ${progress.commands} 件`);
      if (progress.files) summary.push(`変更 ${progress.files} ファイル`);
      if (summary.length) bar.append(element("span", summary.join(" · ")));
    }
    if (limits.length) {
      const usage = element("details", null, "phone-limits");
      const remaining = limit => `${Number(limit.remainingPercent.toFixed(1))}%`;
      const heading = element("summary");
      heading.append(element("span", `利用枠 ${limits.map(remaining).join(" / ")}`), icon("chevron-down"));
      usage.append(heading);
      for (const limit of limits) {
        const reset = limit.resetsAtMs == null ? "" :
          ` · リセット ${new Date(limit.resetsAtMs).toLocaleString([], { month: "numeric", day: "numeric", hour: "numeric", minute: "2-digit" })}`;
        usage.append(element("p", `${limit.label} 残り ${remaining(limit)}${reset}`));
      }
      bar.append(usage);
    }
    bar.hidden = !bar.childElementCount;
  });
}

export function followTranscript() {
  const scroll = $("transcript");
  if (state.following) scroll.scrollTop = scroll.scrollHeight;
  show("latest", !state.following);
}

let loadingOlder = false;
let olderRetryAt = 0;
let lastScroll = 0;

// Fetch the next page about two screens before the reader reaches it.
async function loadOlder() {
  const scroll = $("transcript");
  const near = () => !$("older").hidden && scroll.scrollTop < scroll.clientHeight * 2;
  if (loadingOlder || !state.online || !state.detail || Date.now() < olderRetryAt || !scroll.clientHeight || !near()) return;
  loadingOlder = true;
  const oldest = () => state.earlier[0] || state.detail?.turns[0];
  const { index: before, part: beforePart } = oldest();
  const route = state.route;
  let loaded = false;
  try {
    const page = await rpc("phone.detail", { ...state.target, before, beforePart, web: true });
    // Safari drops a position set while the page is still gliding.
    while (performance.now() - lastScroll < 100) await new Promise(resolve => setTimeout(resolve, 50));
    const first = oldest();
    if (route !== state.route || first?.index !== before || first.part !== beforePart || !page.turns.length) return;
    const top = scroll.getBoundingClientRect().top;
    const anchor = [...$("turns").children].find(node => node.getBoundingClientRect().bottom > top);
    const place = anchor?.getBoundingClientRect().top;
    state.earlier.unshift(...page.turns);
    drawTurns();
    if (state.following) followTranscript();
    else if (anchor) scroll.scrollTop += anchor.getBoundingClientRect().top - place;
    loaded = true;
  } catch (error) {
    olderRetryAt = Date.now() + 5000;
    if (error !== unreachable && !isBusy(error)) handleError(error);
  } finally {
    loadingOlder = false;
  }
  if (loaded) loadOlder();
}

async function changePermission(event) {
  const select = event.currentTarget;
  const route = state.route;
  const previousMode = state.detail?.permissionMode;
  select.disabled = true;
  try {
    await rpc("phone.setPermission", { ...state.target, mode: select.value });
    restartRefresh();
  } catch (error) {
    if (state.route === route && state.detail) {
      select.value = previousMode;
      if (select.selectedIndex < 0) select.selectedIndex = 0;
      syncPick(select);
      if (state.detail.permissionMode !== previousMode) delete select.dataset.content;
    }
    handleError(error);
  } finally {
    select.disabled = false;
  }
}

$("thread-permission").addEventListener("change", changePermission);
$("transcript").addEventListener("scroll", () => {
  const scroll = $("transcript");
  state.following = scroll.scrollHeight - scroll.clientHeight - scroll.scrollTop <= 24;
  show("latest", !state.following);
  lastScroll = performance.now();
  loadOlder();
}, { passive: true });
$("latest").addEventListener("click", () => { state.following = true; followTranscript(); });

// The keyboard, composer and late images can move the bottom between replies.
const followResize = new ResizeObserver(() => {
  if (state.detail && state.following) followTranscript();
});
followResize.observe($("transcript"));
followResize.observe($("turns"));
