import { $, element, icon, renderValue, setThreadStatus, show, statusLabel, syncPick } from "./dom.js";
import { cacheDetail, isActive, plainModel, providerName, state, target, threadStatusName } from "./session.js";
import { setImagePreserver } from "./images.js";
import { setScrollPreserver } from "./scroll.js";
import { clock } from "./motion.js";
import { handleError, isBusy, rpc, unreachable } from "./connection.js";
import { sidebarThreads } from "./list.js";
import { drawApprovals, drawQueue } from "./approvals.js";
import { drawTurns } from "./turns.js";
import { settleOutbox } from "./outbox.js";
import { updateComposer } from "./composer.js";
import { heading, restartRefresh } from "./route.js";

const turnPart = turn => turn.part || 0;
const turnKey = turn => `${turn.index}:${turnPart(turn)}`;
// Long turns arrive in fixed parts, so position in the conversation is the turn and its part.
const compareTurns = (a, b) => a.index - b.index || turnPart(a) - turnPart(b);

function mergeTurns(older, newer) {
  const byKey = new Map();
  for (const turn of older) byKey.set(turnKey(turn), turn);
  for (const turn of newer) byKey.set(turnKey(turn), turn);
  return [...byKey.values()].sort(compareTurns);
}

function isContinuousTurn(prevLast, prevStatus, first, prevTotalTurns, nextTotalTurns) {
  if (first.index === prevLast.index) {
    return turnPart(first) === turnPart(prevLast) + 1 && Boolean(prevLast.continues);
  }
  return !isActive(prevStatus) && !prevLast.continues && turnPart(first) === 0 &&
    (first.index === prevLast.index + 1 ||
      (prevTotalTurns != null && nextTotalTurns != null && nextTotalTurns === prevTotalTurns + 1));
}

const itemSelector = ".message, .work, .image-gallery, .notice, .turn-footer";
const fallbackIds = ["approvals", "outbox", "queue", "activity"];

let olderLoad = null;
let olderInsertId = 0;
let olderRetryAt = 0;
let bridgeLoad = null;
let bridgeFailed = false;
let bridgeRetryAt = 0;
let turnsStatus = null;
let frozenPrevStatus = null;
let frozenPrevTotalTurns = null;
let expectedScrollTop = null;
let lastKnownScrollTop = 0;
let lastScroll = 0;
let touching = false;

export function setScrollTop(scroll, next) {
  const before = scroll.scrollTop;
  scroll.scrollTop = next;
  const actual = scroll.scrollTop;
  if (actual !== before) expectedScrollTop = actual;
  lastKnownScrollTop = actual;
}

function captureAnchor(scroll) {
  const scrollerTop = scroll.getBoundingClientRect().top;
  const candidates = [];
  const push = (node, kind, keys) => {
    candidates.push({ node, kind, offset: node.getBoundingClientRect().top - scrollerTop, ...keys });
  };
  const turnsBody = $("turns");
  let turn = null;
  for (const child of turnsBody.children) {
    if (child.classList?.contains("turn") && child.getBoundingClientRect().bottom > scrollerTop) {
      turn = child;
      break;
    }
  }
  if (turn) {
    const turnIndex = turn.dataset.index;
    const item = Array.from(turn.children).find(child =>
      child.matches?.(itemSelector) && child.getBoundingClientRect().bottom > scrollerTop);
    if (item) {
      const itemIndex = item.dataset.item;
      const workKey = item.dataset.work;
      let leaf = null;
      const isAssistant = item.classList.contains("assistant");
      if (isAssistant) {
        leaf = Array.from(item.children).find(child =>
          !child.classList.contains("message-actions") && child.getBoundingClientRect().bottom > scrollerTop);
      } else if (item.classList.contains("work") && item.open) {
        const content = item.querySelector(".work-content");
        if (content) {
          leaf = Array.from(content.children).find(child =>
            child.classList.contains("work-entry") && child.getBoundingClientRect().bottom > scrollerTop);
        }
      }
      if (leaf) {
        push(leaf, "leaf", {
          turnIndex,
          itemIndex,
          workKey: leaf.dataset.work || workKey,
          leafIndex: isAssistant ? Array.from(item.children).indexOf(leaf) : null,
          isWorkLeaf: !isAssistant,
        });
      }
      push(item, "item", { turnIndex, itemIndex, workKey });
    }
    push(turn, "turn", { turnIndex });
    return candidates;
  }
  for (const id of fallbackIds) {
    const node = $(id);
    if (node && !node.hidden && node.childElementCount && node.getBoundingClientRect().bottom > scrollerTop) {
      push(node, "fallback", { fallbackId: id });
      break;
    }
  }
  return candidates;
}

function findTurn(turnIndex) {
  if (turnIndex == null) return null;
  for (const child of $("turns").children) {
    if (child.dataset?.index === turnIndex) return child;
  }
  return null;
}

function findItem(turn, candidate) {
  if (!turn) return null;
  if (candidate.itemIndex != null) {
    for (const child of turn.children) {
      if (child.dataset?.item === candidate.itemIndex) return child;
    }
  }
  if (candidate.workKey != null) {
    for (const child of turn.children) {
      if (child.dataset?.work === candidate.workKey) return child;
    }
  }
  return null;
}

function resolveCandidate(candidate) {
  if (candidate.node?.isConnected) return candidate.node;
  if (candidate.kind === "fallback") return $(candidate.fallbackId);
  const turn = findTurn(candidate.turnIndex);
  if (!turn) return null;
  if (candidate.kind === "turn") return turn;
  if (candidate.kind === "item") return findItem(turn, candidate);
  if (candidate.kind === "leaf") {
    if (candidate.isWorkLeaf && candidate.workKey != null) {
      for (const entry of turn.querySelectorAll(".work-entry[data-work]")) {
        if (entry.dataset.work === candidate.workKey) return entry;
      }
      return null;
    }
    const item = findItem(turn, candidate);
    if (item && candidate.leafIndex != null && candidate.leafIndex >= 0) {
      const child = item.children[candidate.leafIndex];
      if (child && !child.classList.contains("message-actions")) return child;
    }
  }
  return null;
}

function restoreAnchor(scroll, candidates) {
  const scrollerTop = scroll.getBoundingClientRect().top;
  for (const candidate of candidates) {
    const target = resolveCandidate(candidate);
    if (!target || (candidate.kind === "fallback" && (target.hidden || !target.childElementCount))) continue;
    const delta = (target.getBoundingClientRect().top - scrollerTop) - candidate.offset;
    if (Math.abs(delta) >= 0.5) setScrollTop(scroll, scroll.scrollTop + delta);
    return { candidate, target };
  }
  return null;
}

// Safari drops a position set while the page is still gliding, touching, or bouncing.
async function waitForScrollSettle(stillValid) {
  const scroll = $("transcript");
  while (stillValid() && (touching || scroll.scrollTop < 0 || performance.now() - lastScroll < 100)) {
    await new Promise(resolve => setTimeout(resolve, 50));
  }
}

function verifyAnchorNextFrame(scroll, route, anchored) {
  if (!anchored || state.following) return;
  const scrollStamp = lastScroll;
  const insertId = ++olderInsertId;
  requestAnimationFrame(() => {
    if (insertId !== olderInsertId || route !== state.route || touching ||
        lastScroll !== scrollStamp || state.following) return;
    const target = resolveCandidate(anchored.candidate);
    if (!target || (anchored.candidate.kind === "fallback" && (target.hidden || !target.childElementCount))) return;
    const delta = (target.getBoundingClientRect().top - scroll.getBoundingClientRect().top) - anchored.candidate.offset;
    if (Math.abs(delta) >= 1) setScrollTop(scroll, scroll.scrollTop + delta);
  });
}

function preserveWithAnchor(fn) {
  const scroll = $("transcript");
  if (state.following || !state.detail || $("conversation").hidden || !scroll.clientHeight) {
    const result = fn();
    if (state.following && state.detail) followTranscript();
    return { result, anchored: null };
  }
  const candidates = captureAnchor(scroll);
  const result = fn();
  const anchored = candidates.length ? restoreAnchor(scroll, candidates) : null;
  return { result, anchored };
}

export function preserveTranscript(fn) {
  return preserveWithAnchor(fn).result;
}

function clearFreeze() {
  state.frozenTurns = null;
  bridgeLoad = null;
  bridgeFailed = false;
  bridgeRetryAt = 0;
  frozenPrevStatus = null;
  frozenPrevTotalTurns = null;
}

function unfreezeTurns() {
  if (!state.frozenTurns) return;
  clearFreeze();
  state.earlier = [];
  state.reachedStart = false;
  olderInsertId += 1;
  if (state.detail) drawTurns();
}

export function jumpToLatest() {
  state.following = true;
  unfreezeTurns();
  followTranscript();
}

export function resetTranscriptScroll() {
  olderLoad = null;
  olderInsertId += 1;
  olderRetryAt = 0;
  turnsStatus = null;
  clearFreeze();
  expectedScrollTop = null;
  lastKnownScrollTop = 0;
  lastScroll = 0;
  touching = false;
  state.reachedStart = false;
}

async function bridgeGap(detail, retries = 0) {
  const first = detail?.turns[0];
  if (!first || !state.frozenTurns || bridgeLoad || bridgeFailed || Date.now() < bridgeRetryAt) return;
  const scroll = $("transcript");
  const route = state.route;
  const targetKey = turnKey(first);
  const token = {};
  bridgeLoad = token;
  let bridged = false;
  try {
    const bridge = await rpc("phone.detail", { ...state.target, before: first.index, beforePart: turnPart(first), web: true });
    await waitForScrollSettle(() => bridgeLoad === token && route === state.route && Boolean(state.frozenTurns));
    if (bridgeLoad !== token || route !== state.route || !state.frozenTurns || !state.detail) return;
    const currentFirst = state.detail.turns[0];
    if (!currentFirst || !bridge.turns.length) {
      bridgeFailed = true;
      return;
    }
    const frozenLast = state.frozenTurns.at(-1);
    const connected = !frozenLast || compareTurns(bridge.turns[0], frozenLast) <= 0 ||
      isContinuousTurn(frozenLast, frozenPrevStatus, bridge.turns[0], frozenPrevTotalTurns, bridge.totalTurns);
    if (!connected) {
      bridgeFailed = true;
      return;
    }
    if (turnKey(currentFirst) !== targetKey) {
      bridgeLoad = null;
      if (retries < 3) bridgeGap(state.detail, retries + 1);
      else bridgeFailed = true;
      return;
    }
    const frozenFirst = state.frozenTurns[0];
    const relevant = bridge.turns.filter(turn => !frozenFirst || compareTurns(turn, frozenFirst) >= 0);
    const merged = mergeTurns(state.frozenTurns, relevant).filter(turn => compareTurns(turn, currentFirst) < 0);
    state.earlier = merged;
    clearFreeze();
    const { anchored } = preserveWithAnchor(() => drawTurns());
    verifyAnchorNextFrame(scroll, route, anchored);
    bridged = true;
  } catch (error) {
    if (bridgeLoad === token) {
      if (error === unreachable || isBusy(error)) {
        bridgeRetryAt = Date.now() + 5000;
      } else {
        bridgeFailed = true;
      }
    }
  } finally {
    if (bridgeLoad === token) bridgeLoad = null;
  }
  if (bridged) loadOlder();
}

export function applyDetail(detail, fresh = true) {
  const previous = state.detail;
  const prevStatus = previous ? (turnsStatus ?? previous.thread.status) : null;
  const prevFrozen = state.frozenTurns;
  const changed = previous !== detail && (!previous || JSON.stringify(previous) !== JSON.stringify(detail));
  const first = detail.turns[0];
  let needBridge = false;
  if (previous && detail.totalTurns < previous.totalTurns) {
    if (state.following) {
      state.earlier = [];
      clearFreeze();
      state.reachedStart = false;
    } else {
      const prior = state.frozenTurns || state.earlier;
      clearFreeze();
      state.reachedStart = false;
      state.earlier = first ? prior.filter(turn => compareTurns(turn, first) < 0) : [];
    }
  } else if (previous && first) {
    state.earlier = state.earlier.filter(turn => compareTurns(turn, first) < 0);
    const prevLast = previous.turns.at(-1);
    if (!prevLast || compareTurns(prevLast, first) >= 0) {
      if (!state.frozenTurns) {
        state.earlier = mergeTurns(state.earlier, previous.turns.filter(turn => compareTurns(turn, first) < 0));
      }
    } else if (isContinuousTurn(prevLast, prevStatus, first, previous.totalTurns, detail.totalTurns)) {
      if (!state.frozenTurns) {
        state.earlier = mergeTurns(state.earlier, previous.turns);
      }
    } else if (state.following) {
      state.earlier = [];
      clearFreeze();
      state.reachedStart = false;
    } else {
      if (!state.frozenTurns) {
        state.frozenTurns = mergeTurns(state.earlier, previous.turns);
        frozenPrevStatus = prevStatus;
        frozenPrevTotalTurns = previous.totalTurns;
        bridgeFailed = false;
        bridgeRetryAt = 0;
      }
    }
    if (state.frozenTurns) needBridge = true;
  }
  const turnsChanged = !previous || prevFrozen !== state.frozenTurns ||
    (!state.frozenTurns && (
      previous.totalTurns !== detail.totalTurns ||
      previous.thread.status !== detail.thread.status ||
      JSON.stringify(previous.turns) !== JSON.stringify(detail.turns)
    ));
  if (!previous || fresh || detail.turns !== previous.turns) turnsStatus = detail.thread.status;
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
  if (turnsChanged) preserveTranscript(() => drawTurns());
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
  if (needBridge) bridgeGap(detail);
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
    const limitsOpen = Boolean(bar.querySelector("details.phone-limits[open]"));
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
      usage.open = limitsOpen;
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
  if (state.following) setScrollTop(scroll, scroll.scrollHeight);
  show("latest", !state.following);
}

// Fetch the next page about two screens before the reader reaches it.
async function loadOlder() {
  const scroll = $("transcript");
  const near = () => !$("older").hidden && scroll.scrollTop < scroll.clientHeight * 2;
  if (olderLoad || !state.online || !state.detail || Date.now() < olderRetryAt || !scroll.clientHeight || !near()) return;
  const oldest = () => state.frozenTurns ? state.frozenTurns[0] : (state.earlier[0] || state.detail?.turns[0]);
  const startOldest = oldest();
  if (!startOldest) return;
  const before = startOldest.index;
  const beforePart = turnPart(startOldest);
  const route = state.route;
  const token = {};
  olderLoad = token;
  let loaded = false;
  try {
    const page = await rpc("phone.detail", { ...state.target, before, beforePart, web: true });
    await waitForScrollSettle(() => olderLoad === token && route === state.route);
    const first = oldest();
    if (olderLoad !== token || route !== state.route || !first ||
        first.index !== before || turnPart(first) !== beforePart) return;
    if (!page.turns.length) {
      state.reachedStart = true;
      preserveTranscript(() => drawTurns());
      return;
    }
    const beforeCount = (state.frozenTurns || state.earlier).length;
    if (state.frozenTurns) {
      state.frozenTurns = mergeTurns(page.turns, state.frozenTurns);
    } else {
      state.earlier = mergeTurns(page.turns, state.earlier);
    }
    const afterCount = (state.frozenTurns || state.earlier).length;
    const { anchored } = preserveWithAnchor(() => drawTurns());
    verifyAnchorNextFrame(scroll, route, anchored);
    loaded = afterCount > beforeCount;
  } catch (error) {
    if (olderLoad === token) {
      olderRetryAt = Date.now() + 5000;
      if (error !== unreachable && !isBusy(error)) handleError(error);
    }
  } finally {
    if (olderLoad === token) olderLoad = null;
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

setScrollPreserver((frame, update) => {
  if (!frame?.closest?.(".transcript")) return update();
  return preserveTranscript(update);
});
setImagePreserver((thumbnail, update) => {
  if (!thumbnail?.closest?.(".transcript")) return update();
  return preserveTranscript(update);
});

const transcriptScroll = $("transcript");
const updateTouch = event => { touching = Boolean(event.touches?.length); };
transcriptScroll.addEventListener("touchstart", updateTouch, { passive: true });
transcriptScroll.addEventListener("touchend", updateTouch, { passive: true });
transcriptScroll.addEventListener("touchcancel", updateTouch, { passive: true });
window.addEventListener("blur", () => { touching = false; });
document.addEventListener("visibilitychange", () => { touching = false; });

$("thread-permission").addEventListener("change", changePermission);
transcriptScroll.addEventListener("scroll", () => {
  const scroll = $("transcript");
  if (!state.detail || $("conversation").hidden || !scroll.clientHeight) return;
  const currentTop = scroll.scrollTop;
  if (expectedScrollTop !== null && Math.abs(currentTop - expectedScrollTop) <= 1) {
    expectedScrollTop = null;
    lastKnownScrollTop = currentTop;
    return;
  }
  expectedScrollTop = null;
  const gap = scroll.scrollHeight - scroll.clientHeight - currentTop;
  const previousTop = lastKnownScrollTop;
  lastKnownScrollTop = currentTop;
  if (state.following) {
    if (currentTop < previousTop && gap > 24) state.following = false;
  } else if (currentTop > previousTop && gap <= 24) {
    state.following = true;
    if (state.frozenTurns) {
      unfreezeTurns();
      followTranscript();
    }
  }
  show("latest", !state.following);
  lastScroll = performance.now();
  loadOlder();
}, { passive: true });
$("latest").addEventListener("click", jumpToLatest);

// The keyboard, composer and late images can move the bottom between replies.
const followResize = new ResizeObserver(() => {
  if (state.detail && state.following) followTranscript();
});
followResize.observe(transcriptScroll);
followResize.observe($("turns"));
