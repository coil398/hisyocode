import { $, arrange, button, chevron, element, icon, iconButton, show } from "./dom.js";
import { isActive, state } from "./session.js";
import { gallery, installMarkdownImages } from "./images.js";
import { copyText, markdownMessage } from "./markdown.js";
import { scrollX } from "./scroll.js";
import { clock } from "./motion.js";
import { focusPromptEnd, insertPrompt } from "./composer.js";
import { showDiff } from "./diff.js";
import { openLaunch } from "./launch.js";
import { openFile } from "./views.js";

const steps = {
  command: ["terminal", "コマンドを実行"], thought: ["ellipsis", "思考"],
  file: ["file-diff", "ファイルを編集"], search: ["search", "検索"],
  web: ["globe", "ウェブを表示"], attachment: ["image", "添付"],
};

export function drawTurns() {
  const turns = [...state.earlier, ...state.detail.turns];
  show("older", turns.length < state.detail.totalTurns && turns.length > 0);
  const body = $("turns");
  const old = new Map(Array.from(body.children, node => [node.dataset.index, node]));
  arrange(body, turns.map(turn => {
    const index = String(turn.index);
    const last = turn === turns.at(-1);
    const view = {
      last,
      running: last && state.detail.thread.status === "running",
      active: last && isActive(state.detail.thread.status),
      stopped: last && state.detail.thread.status === "interrupted",
    };
    const prior = old.get(index);
    const content = JSON.stringify([turn.items, turn.work_logs, turn.work_log_times,
      view.running, view.active, view.stopped, view.running && turn.activity?.text]);
    if (prior?.dataset.content === content) return prior;
    const block = prior || element("div", null, "turn");
    block.dataset.index = index;
    block.dataset.content = content;
    block.toggleAttribute("data-enter", !prior && last && old.size > 0);
    drawTurn(block, turn, view);
    return block;
  }));
}

const messageItem = item => (item.kind === "assistant" || item.kind === "user") && item.text;
const nodeSources = new WeakMap();

function drawTurn(block, turn, { running, active, stopped }) {
  const opened = new Set(Array.from(block.querySelectorAll("details[data-work][open]"), entry => entry.dataset.work));
  // Reuse unchanged nodes so a live update keeps selections, open actions, images and scroll positions.
  const drawn = new Map();
  for (const node of block.querySelectorAll(":scope > *, .work-entry")) {
    const source = nodeSources.get(node);
    if (source) drawn.set(source, [...(drawn.get(source) || []), node]);
  }
  const keep = (values, create) => {
    const source = JSON.stringify(values);
    const node = drawn.get(source)?.shift() || create();
    if (node) nodeSources.set(node, source);
    return node;
  };
  const interrupted = stopped ? turn.items.findLastIndex(messageItem) : -1;
  const last = turn.items.findLastIndex(messageItem);
  const footed = !active && turn.items[last]?.kind === "assistant" ? last : -1;
  const nodes = [];
  const addGallery = images => {
    const node = keep(["images", images], () => gallery(images));
    if (node) nodes.push(node);
  };
  let work;
  let groupStart = 0;
  let toolImages = [];
  const finishWork = isLast => {
    if (work) {
      const activity = running && isLast ? turn.activity?.text || "" : null;
      arrange(work.group.querySelector(".work-content"), work.entries);
      drawWorkHeader(work.group, turn, work.start, activity);
    }
    if (toolImages.length) addGallery(toolImages);
    toolImages = [];
    work = null;
  };
  for (const [index, item] of turn.items.entries()) {
    if (item.kind === "toolImages") {
      toolImages.push(...(item.images || []));
      continue;
    }
    if (["user", "assistant", "notice", "error", "images"].includes(item.kind)) {
      finishWork();
      groupStart = index + 1;
    }
    if (!item.text && !item.detail && !item.tool && !item.images?.length) continue;
    if (item.kind === "user" || item.kind === "assistant") {
      const message = keep([item.kind, item.text, item.images, index === interrupted],
        () => messageNode(item, index === interrupted));
      const actions = message.querySelector(":scope > .message-actions");
      if (index === footed) actions?.remove();
      else if (!actions && item.text) message.append(messageActions(item.text));
      nodes.push(message);
    } else if (item.kind === "images") {
      addGallery(item.images || []);
    } else if (item.kind === "notice" || item.kind === "error") {
      nodes.push(keep([item.kind, item.text], () =>
        element("p", item.text, item.kind === "error" ? "notice status-error" : "notice muted")));
    } else {
      if (!work) {
        const start = groupStart;
        work = { start, entries: [], group: keep(["work", start], () => workGroup(start)) };
        nodes.push(work.group);
      }
      work.entries.push(keep([index, item], () => workEntry(item, index, opened)));
    }
  }
  finishWork(true);
  const canDiff = (!active || turn.items.some(item => item.kind === "file")) &&
    turn.items.some(item => ["user", "file", "command"].includes(item.kind));
  if (canDiff || footed >= 0) {
    nodes.push(keep(["footer", canDiff, turn.items[footed]?.text], () => turnFooter(turn.index, canDiff, turn.items[footed]?.text)));
  }
  arrange(block, nodes);
}

function turnFooter(index, canDiff, text) {
  const footer = element("div", null, "turn-footer");
  if (canDiff) {
    const diff = button(null, () => showDiff(index), "quiet line-button");
    diff.append(icon("file-diff"), element("span", "このターンの差分"));
    footer.append(diff);
  }
  if (text) footer.append(messageActions(text));
  return footer;
}

function messageNode(item, interrupted) {
  let message;
  if (item.kind === "user") {
    message = element("div", null, "message user");
    message.append(element("p", item.text, "bubble"));
  } else {
    message = markdownMessage(item.text, icon, openFile);
    installMarkdownImages(message, item.images);
  }
  if (interrupted) message.append(element("span", "中断", "message-state"));
  return message;
}

function workGroup(start) {
  const group = element("details", null, "work");
  group.dataset.work = `group-${start}`;
  const clip = element("div", null, "disclosure-content");
  clip.append(element("div", null, "work-content"));
  group.append(element("summary", null, "line-button"), clip);
  return group;
}

// activity is null when the group has finished, and empty while its current step has no name.
function drawWorkHeader(group, turn, start, activity) {
  const header = group.firstElementChild;
  const timing = turn.work_log_times?.[start];
  const content = JSON.stringify([turn.work_logs?.[start], timing, activity]);
  if (header.dataset.content !== content) {
    header.dataset.content = content;
    const label = element("span", turn.work_logs?.[start] || "作業", "work-label");
    header.replaceChildren(chevron(), label);
    if (activity) header.append(element("span", activity, "work-label work-current shimmer"));
    else if (activity === "") label.classList.add("shimmer");
    if (timing?.elapsed) header.append(element("time", timing.elapsed));
    if (timing?.startedAt != null) {
      const time = element("time", clock(timing.startedAt));
      time.dataset.started = String(timing.startedAt);
      header.append(time);
    }
  }
  group.classList.toggle("is-running", activity !== null);
  for (const step of group.querySelectorAll(".work-step .work-label")) {
    step.classList.toggle("shimmer", Boolean(activity) && step.textContent === activity);
  }
}

function workEntry(item, index, opened) {
  const [mark, name] = steps[item.kind] || ["terminal", "操作"];
  const command = item.arguments || (!item.tool && item.text);
  const hasOutput = command || item.detail;
  const entry = element(hasOutput ? "details" : "div", null, "work-entry");
  const header = element(hasOutput ? "summary" : "div", null, "line-button work-step");
  header.append(icon(mark), element("span", item.tool?.text || name, "work-label"));
  entry.append(header);
  if (!hasOutput) return entry;
  entry.dataset.work = `tool-${index}`;
  entry.open = opened.has(entry.dataset.work);
  header.append(chevron());
  const output = element("div", null, "work-output");
  if (command) output.append(scrollX(element("pre", command), "コマンド"));
  if (item.detail) output.append(scrollX(element("pre", item.detail), "出力"));
  const clip = element("div", null, "disclosure-content");
  clip.append(output);
  entry.append(clip);
  return entry;
}

const quoted = text => text.split("\n").map(line => `> ${line}`).join("\n");

function messageActions(text) {
  const actions = element("div", null, "message-actions");
  actions.setAttribute("role", "group");
  actions.setAttribute("aria-label", "メッセージの操作");
  const status = element("span", null, "sr-only");
  status.setAttribute("role", "status");
  const copy = iconButton("copy", "コピー", async () => {
    let copied = false;
    try { copied = await copyText(text); } catch { /* Reported below. */ }
    status.textContent = copied ? "コピーしました" : "コピーできませんでした";
    copy.replaceChildren(icon(copied ? "check" : "circle-alert"));
    setTimeout(() => copy.replaceChildren(icon("copy")), 1500);
  });
  const quote = iconButton("quote", "引用", () => {
    closeActions();
    insertPrompt(quoted(text));
    focusPromptEnd($("prompt"));
  });
  const spawn = iconButton("message-square-plus", "新しいスレッド", () => {
    closeActions();
    const { thread, model, effort, permissionMode } = state.detail;
    openLaunch({ source: { thread, model, effort, permissionMode }, spawnQuote: quoted(text) });
  });
  actions.append(copy, quote, spawn, status);
  return actions;
}

function closeActions(except) {
  for (const message of $("turns").querySelectorAll(".message[data-open]")) {
    if (message !== except) message.removeAttribute("data-open");
  }
}

$("turns").addEventListener("click", event => {
  const message = event.target.closest(".message");
  if (!message?.querySelector(":scope > .message-actions") ||
      event.target.closest("a, button, summary, .scroll-x, .message-actions") || !getSelection().isCollapsed) return;
  closeActions(message);
  message.toggleAttribute("data-open");
});
