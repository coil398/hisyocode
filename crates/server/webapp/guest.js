"use strict";

const title = document.querySelector("#title");
const connection = document.querySelector("#connection");
const transcript = document.querySelector("#transcript");
const sent = document.querySelector("#sent");
const replies = document.querySelector("#replies");
const form = document.querySelector("#reply");
const author = document.querySelector("#author");
const input = document.querySelector("#text");
const button = form.querySelector("button");
const feedback = document.querySelector("#feedback");
const statuses = {
  running: "実行中", waitingApproval: "要対応", completed: "完了",
  interrupted: "停止", failed: "失敗", unknown: "",
};
const decisions = { pending: "ホストが確認するまでお待ちください", approved: "送信を承認しました", rejected: "却下しました" };
const storageKey = "hisyocode.guest.session";
const defaultTitle = title.textContent;
let current;
let exchange = Promise.resolve();
let timer;
let lastTurns;
let lastReplies;

function clearConversation() {
  title.textContent = defaultTitle;
  document.title = defaultTitle;
  form.hidden = true;
  button.disabled = true;
  sent.hidden = true;
  transcript.replaceChildren();
  replies.replaceChildren();
  lastTurns = lastReplies = undefined;
}

function active(view) {
  return view === current && !view.invalid;
}

function invalidate(view) {
  view.invalid = true;
  clearTimeout(timer);
  sessionStorage.removeItem(storageKey);
  clearConversation();
  author.value = input.value = feedback.textContent = "";
  connection.textContent = "このリンクは期限切れまたは無効です";
}

class GuestUnavailable extends Error {}

async function request(view, path, body) {
  const headers = { "Content-Type": "application/json" };
  if (view.session) headers["X-Hisyocode-Guest-Session"] = view.session;
  let response;
  try {
    response = await fetch(path, {
      method: "POST", headers, body: JSON.stringify(body), cache: "no-store",
    });
  } catch {
    throw new GuestUnavailable("一時的に接続できませんでした");
  }
  if (!active(view) && (path !== "/guest/session" || !response.ok)) return null;
  if (response.status === 401) {
    invalidate(view);
    return null;
  }
  if (response.status === 503) {
    throw new GuestUnavailable("一時的に接続できませんでした");
  }
  if (response.status === 429) {
    throw new GuestUnavailable("アクセスが集中しています");
  }
  if (response.status === 404) {
    clearConversation();
    throw new Error("会話を表示できませんでした");
  }
  let data;
  try {
    data = await response.json();
  } catch {
    throw new GuestUnavailable("一時的に接続できませんでした");
  }
  if (!response.ok) throw new Error(data.error);
  return data;
}

function show(view, data) {
  title.textContent = data.thread.title || defaultTitle;
  document.title = title.textContent;
  connection.textContent = statuses[data.thread.status] || "";
  const turnSnapshot = JSON.stringify(data.thread.turns);
  if (turnSnapshot !== lastTurns) {
    const messages = data.thread.turns.flat().map(message => {
      const element = document.createElement("div");
      element.classList.add("message", message.role === "user" ? "user" : "assistant");
      element.textContent = message.text;
      return element;
    });
    transcript.replaceChildren(...messages);
    lastTurns = turnSnapshot;
  }
  const replySnapshot = JSON.stringify(data.replies);
  if (replySnapshot !== lastReplies) {
    replies.replaceChildren(...data.replies.map(reply => {
      const item = document.createElement("li");
      item.textContent = `${reply.text} — ${decisions[reply.status]}`;
      return item;
    }));
    lastReplies = replySnapshot;
  }
  sent.hidden = !data.replies.length;
  form.hidden = !data.allowReplies;
  button.disabled = form.hidden || view.sending;
}

async function refresh(view) {
  try {
    const data = await request(view, "/guest/rpc", { method: "guest.thread", body: {} });
    if (data && active(view)) show(view, data);
  } catch {
    if (active(view)) connection.textContent = "会話を読み込めませんでした。再接続しています";
  } finally {
    if (active(view)) timer = setTimeout(() => refresh(view), 3000);
  }
}

form.addEventListener("submit", async event => {
  event.preventDefault();
  const view = current;
  if (form.hidden || button.disabled) return;
  view.sending = button.disabled = true;
  const sentText = input.value;
  try {
    const result = await request(view, "/guest/rpc", {
      method: "guest.reply", body: { author: author.value, text: sentText },
    });
    if (result && active(view)) {
      if (input.value === sentText) input.value = "";
      feedback.textContent = "ホストに確認を依頼しました";
    }
  } catch (error) {
    if (active(view)) feedback.textContent = error.message || "返信を送れませんでした";
  } finally {
    view.sending = false;
    if (active(view)) button.disabled = form.hidden;
  }
});

function start() {
  const hash = location.hash;
  const token = new URLSearchParams(hash.slice(1)).get("g");
  const view = { session: null, invalid: false, sending: false };
  current = view;
  clearTimeout(timer);
  clearConversation();
  author.value = input.value = feedback.textContent = "";
  connection.textContent = "";

  // Each exchange uses the session from the preceding exchange in this tab.
  function connect() {
    exchange = exchange.then(async () => {
      if (!active(view) || location.hash !== hash) return;
      if (token !== null) {
        view.session = sessionStorage.getItem(storageKey);
        const result = await request(view, "/guest/session", { token });
        if (!result) return;
        sessionStorage.setItem(storageKey, result.session);
        if (!active(view) || location.hash !== hash) return;
        history.replaceState(null, "", location.pathname);
      }
      view.session = sessionStorage.getItem(storageKey);
      if (view.session) void refresh(view);
      else invalidate(view);
    }).catch(error => {
      if (!active(view)) return;
      if (error instanceof GuestUnavailable) {
        connection.textContent = `${error.message}。少し待ってから再試行しています`;
        timer = setTimeout(connect, 3000);
      } else {
        connection.textContent = "共有リンクを開けませんでした";
      }
    });
  }
  connect();
}

window.addEventListener("hashchange", () => {
  if (new URLSearchParams(location.hash.slice(1)).has("g")) start();
});
start();
