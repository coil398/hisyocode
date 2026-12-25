import { $, element, icon, renderValue, setThreadStatus, show, statusLabel, syncPick } from "./dom.js";
import { cacheDetail, isActive, providerName, state, target, threadStatusName } from "./session.js";
import { clock } from "./motion.js";
import { handleError, rpc } from "./connection.js";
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
  heading(detail.thread.title, [providerName(detail.thread.provider), !detail.canSend && detail.model]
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
    handleError(error);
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

$("older").addEventListener("click", olderTurns);
$("thread-permission").addEventListener("change", changePermission);
$("transcript").addEventListener("scroll", () => {
  const scroll = $("transcript");
  state.following = scroll.scrollHeight - scroll.clientHeight - scroll.scrollTop <= 24;
  show("latest", !state.following);
}, { passive: true });
$("latest").addEventListener("click", () => { state.following = true; followTranscript(); });

// The keyboard, composer and late images can move the bottom between replies.
const followResize = new ResizeObserver(() => {
  if (state.detail && state.following) followTranscript();
});
followResize.observe($("transcript"));
followResize.observe($("turns"));
