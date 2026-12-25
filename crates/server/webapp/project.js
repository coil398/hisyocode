import { $, button, chevron, element, icon, renderValue, setThreadStatus } from "./dom.js";
import { state } from "./session.js";
import { handleError, rpc } from "./connection.js";
import { threadHash } from "./list.js";
import { openLaunch } from "./launch.js";
import { act, heading, openThread } from "./route.js";

export function agentProjectId(section) {
  const prefix = "agent-project:";
  return section.id.startsWith(prefix) && !section.id.includes("/") ? section.id.slice(prefix.length) : null;
}

export async function openProjectLaunch(id, board = null, coordinator = false) {
  if (!state.online) return;
  const route = state.route;
  try {
    board ??= await rpc("phone.project", { id });
    if (state.route !== route) return;
    const preferred = board.folder ? { id, name: board.folder.cwd.split(/[\\/]/).filter(Boolean).at(-1), ...board.folder } : null;
    const title = coordinator ? `${board.name}・調整役` : `${board.name} · 新規スレッド`;
    await openLaunch({ preferred, projectLaunch: { title, fields: { project: id, coordinator } } });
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
  if (prompt) row.append(prompt);
  const actions = element("div", null, "project-task-actions");
  const rpcFields = { project: board.id, id: task.id };
  if (proposed) {
    const start = button("開始", () => act(start, "phone.projectTask", { ...rpcFields, action: "start" }));
    const cancel = button("取り消し", () => act(cancel, "phone.projectTask", { ...rpcFields, action: "cancel" }), "quiet");
    actions.append(cancel, start);
  } else if (task.status !== "closed" && task.status !== "starting") {
    const close = button("終わりにする", () => act(close, "phone.projectTask", { ...rpcFields, action: "close" }), "quiet");
    actions.append(close);
  }
  if (actions.childElementCount) row.append(actions);
  return row;
}

export function showProjectError(message) {
  renderValue("project-board", message, panel => panel.replaceChildren(element("p", message, "status-error")));
}

export function renderProjectBoard(board) {
  heading(board.name + " · 状況");
  renderValue("project-board", board, panel => {
    const finished = panel.querySelector("details")?.open ?? false;
    const expanded = new Set([...panel.querySelectorAll("[data-prompt]:not([hidden])")].map(node => node.dataset.prompt));
    const content = element("div", null, "project-board-content");
    if (board.goal) content.append(element("p", board.goal, "project-goal muted"));
    if (board.coordinator) {
      const open = button(null, () => openThread(threadHash({ key: board.coordinator })), "row project-coordinator");
      open.append(icon("message-square"), element("span", "調整役"), icon("chevron-right"));
      content.append(open);
    } else {
      content.append(button("調整役を開始", () => openProjectLaunch(board.id, board, true), "primary"));
    }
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
      const summary = element("summary");
      summary.append(chevron(), `終わった仕事 (${closed.length})`);
      details.open = finished;
      details.append(summary, ...closed);
      content.append(details);
    }
    panel.replaceChildren(content);
  });
}
