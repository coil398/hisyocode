import { $, button, element, errorMessage, renderValue } from "./dom.js";
import { state } from "./session.js";
import { RpcRejection, handleError, invalidReply, revoked, rpc, unreachable } from "./connection.js";
import { followTranscript } from "./conversation.js";
import { focusPromptEnd, photosChanged, promptParts, promptText, setPromptText } from "./composer.js";
import { restartRefresh } from "./route.js";

const sameThread = (a, b) => Boolean(a && b) && (a.key && a.key === b.key || a.threadId && a.threadId === b.threadId);
const retryable = ["PC が応答しませんでした", "PC が処理中です", "PC に接続できません"];
const currentOutbox = () => state.outbox.filter(item => sameThread(item.target, state.target));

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
export function queueSend(text, files, options) {
  const previous = currentOutbox().at(-1);
  const item = {
    // getRandomValues also works on the LAN HTTP origin used for phone pairing.
    id: Array.from(crypto.getRandomValues(new Uint8Array(16)), b => b.toString(16).padStart(2, "0")).join(""),
    target: state.target, text, files, urls: files.map(file => URL.createObjectURL(file)), options,
    now: state.detail.preferSteer && state.detail.canInterrupt && state.detail.canSendNow,
    after: userMessages().at(-1)?.at || [-1, 0, 0], accepted: 0, error: null,
  };
  state.outbox.push(item);
  drawOutbox();
  item.done = Promise.resolve(previous?.done).then(() => deliverSent(item));
}

async function deliverSent(item) {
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
      const temporary = error === unreachable || error === invalidReply ||
        error instanceof RpcRejection && retryable.includes(error.message);
      if (temporary && Date.now() < deadline) {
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

export function clearOutbox() {
  state.outbox.forEach(dropSent);
  $("outbox").replaceChildren();
}

// Hand over to the conversation or the queue as soon as either shows the prompt.
export function settleOutbox() {
  const queue = new Map(state.detail.queue.map(row => [row.id, row]));
  const messages = userMessages();
  let claimed = [-1, 0, 0];
  for (const item of currentOutbox()) {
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
  drawOutbox();
}

export function sentMessage(text, urls = []) {
  const message = element("div", null, "message user");
  if (text.trim()) message.append(element("p", text, "bubble"));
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
  const items = currentOutbox();
  renderValue("outbox", items.map(item => [item.id, item.error]), container => {
    const old = new Map(Array.from(container.children, node => [node.dataset.sent, node]));
    container.replaceChildren(...items.map(item => {
      const message = old.get(item.id) || sentMessage(item.text, item.urls);
      message.dataset.sent = item.id;
      message.querySelector(".sent-failure")?.remove();
      if (item.error) message.append(sentFailure(item));
      return message;
    }));
  });
  followTranscript();
}

function sentFailure(item) {
  const failure = element("div", null, "sent-failure");
  const actions = element("div", null, "queued-actions");
  actions.append(button("再送", () => {
    item.error = null;
    drawOutbox();
    item.done = deliverSent(item);
  }, "quiet"), button("入力欄に戻す", () => restoreSent(item), "quiet"));
  failure.append(element("p", item.error, "status-error"), actions);
  return failure;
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
