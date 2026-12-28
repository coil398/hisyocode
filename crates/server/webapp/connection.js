import { $, element, errorMessage, show, statusLabel } from "./dom.js";
import { state } from "./session.js";
import { showPair } from "./app.js";
import { restartRefresh } from "./route.js";

export const pairingFailed = "PC につながりません。共有 URL と PC の接続サーバーを確認してください";
export const revoked = new Error("接続が解除されました");
export const unreachable = new Error(pairingFailed);
export const listLoading = new Error("スレッド一覧を読み込み中");
export const invalidReply = new Error("PC の応答を読めません");
export class RpcRejection extends Error {}

// The PC is there but busy. Asking again later works.
const busyReplies = ["PC が応答しませんでした", "PC が処理中です", "PC に接続できません"];
export const isBusy = error => error instanceof RpcRejection && busyReplies.includes(error.message);

const waitingDelay = 300;
const lostDelay = 4000;
const restoredDuration = 2000;
let everOnline = false;
let noticeTimer;

function connectionNotice(kind, text) {
  $("connection").dataset.kind = kind;
  statusLabel($("connection-label"), text, kind === "waiting");
  show("reconnect", kind === "lost");
  show("connection", true);
}

// The page keeps retrying. This only says why the conversation is still empty.
export function drawUnread(text, loading = false) {
  if (!state.target || state.detail || $("turns").textContent === text) return;
  $("turns").replaceChildren(element("p", text, loading ? "loading muted shimmer" : "empty-page"));
}

function updateWaiting() {
  const elapsed = Date.now() - state.connectionSince;
  if (elapsed >= lostDelay) {
    drawUnread("PC と切断中のため、会話を表示できません");
    return connectionNotice("lost", "PC と切断中");
  }
  if (elapsed >= waitingDelay) connectionNotice("waiting", "接続中");
  noticeTimer = setTimeout(updateWaiting, (elapsed < waitingDelay ? waitingDelay : lostDelay) - elapsed);
}

export function setOnline(online) {
  const changed = state.online !== online;
  state.online = online;
  if (online && changed) {
    clearTimeout(noticeTimer);
    // A normal connection stays quiet. Only a visible interruption reports its end.
    if (everOnline && !$("connection").hidden) {
      connectionNotice("restored", "接続しました");
      noticeTimer = setTimeout(() => show("connection", false), restoredDuration);
    } else show("connection", false);
    everOnline = true;
  } else if (!online) {
    clearTimeout(noticeTimer);
    if (changed || !state.connectionSince) state.connectionSince = Date.now();
    if (changed) show("connection", false);
    updateWaiting();
  }
  for (const id of ["new-thread", "empty-new-thread", "show-diff", "open-workspace"]) $(id).disabled = !online;
  for (const id of ["compose", "pending", "approvals", "queue"]) $(id).inert = !online;
}

export function resetConnection() {
  setOnline(false);
  clearTimeout(noticeTimer);
  show("connection", false);
  everOnline = false;
  replies.clear();
  socket?.close();
  socket = null;
}

export function handleError(error, id) {
  if (error === revoked) showPair();
  if (error === unreachable && state.connected) { setOnline(false); return; }
  if (error instanceof RpcRejection) drawUnread("会話を読み込めませんでした");
  errorMessage(error, error === revoked ? "error" : id);
}

let nextId = 0;
const rpcFrame = (method, body) => ({ id: String(++nextId), method, body });

function readReply(frame, reply, sidebarEdit = false) {
  if (reply.id !== frame.id) throw invalidReply;
  if (reply.error === "unauthorized") {
    throw sidebarEdit ? new RpcRejection(revoked.message) : revoked;
  }
  if (frame.method === "phone.list" && reply.error === listLoading.message) throw listLoading;
  if (typeof reply.error === "string" && reply.error) throw new RpcRejection(reply.error);
  if (reply.error != null || !Object.hasOwn(reply, "body")) throw invalidReply;
  return reply.body;
}

export async function request(url, options, limit = 10000) {
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), limit);
  let reply;
  let body;
  try {
    reply = await fetch(url, {
      ...options, method: "POST", cache: "no-store", redirect: "error", signal: controller.signal,
    });
    body = await reply.text();
  } catch {
    throw unreachable;
  } finally {
    clearTimeout(timeout);
  }
  try {
    return { status: reply.status, data: JSON.parse(body) };
  } catch (error) {
    if (!(error instanceof SyntaxError)) throw error;
    return { status: reply.status, data: null };
  }
}

const slowMethods = ["phone.detail", "phone.commit", "phone.git", "phone.gitFile", "phone.review", "phone.prs", "phone.projectTask"];

export async function rpc(method, body = {}, sidebarEdit = false) {
  const frame = rpcFrame(method, body);
  const { status, data } = await request("/phone", {
    headers: { "Content-Type": "application/json" }, body: JSON.stringify(frame),
  }, slowMethods.includes(method) ? 120000 : 10000);
  if (data === null) throw unreachable;
  if (data?.id === frame.id && (status === 200 || typeof data.error === "string" && data.error)) {
    return readReply(frame, data, sidebarEdit);
  }
  if (status === 401) throw revoked;
  throw invalidReply;
}

let socket;
let socketRetryAt = 0;

function socketRead(method, body) {
  const frame = rpcFrame(method, body);
  if (!socket || socket.readyState >= WebSocket.CLOSING) {
    const url = new URL("/phone", location.href);
    url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
    socket = new WebSocket(url);
  }
  const connection = socket;
  return new Promise((resolve, reject) => {
    function finish(error, reply) {
      clearTimeout(timeout);
      connection.removeEventListener("open", send);
      connection.removeEventListener("message", received);
      connection.removeEventListener("close", closed);
      connection.removeEventListener("error", closed);
      if (error) reject(error);
      else resolve(reply);
    }
    function closed() { finish(unreachable); }
    function send() { connection.send(JSON.stringify(frame)); }
    function received(event) {
      try {
        const reply = JSON.parse(event.data);
        if (reply.id === frame.id) finish(null, readReply(frame, reply));
      }
      catch (error) { finish(error); }
    }
    const timeout = setTimeout(closed, 3500);
    connection.addEventListener("message", received);
    connection.addEventListener("close", closed);
    connection.addEventListener("error", closed);
    if (connection.readyState === WebSocket.OPEN) send();
    else connection.addEventListener("open", send, { once: true });
  });
}

// The last full reply for each method. The server answers with its etag alone while nothing changed.
const replies = new Map();

export async function readChanges(read, method, body) {
  const query = JSON.stringify(body);
  const last = replies.get(method);
  const known = last?.query === query ? last.reply : null;
  const reply = await read(method, known ? { ...body, known: known.etag } : body);
  if (known && reply?.unchanged) return known;
  if (reply?.etag) replies.set(method, { query, reply });
  return reply;
}

export async function liveRead(method, body) {
  if (Date.now() >= socketRetryAt) {
    try {
      return await socketRead(method, body);
    } catch (error) {
      if (error !== unreachable && error !== invalidReply && !(error instanceof SyntaxError)) throw error;
      socket?.close();
      socket = null;
      socketRetryAt = Date.now() + 5000;
    }
  }
  return rpc(method, body);
}

$("reconnect").addEventListener("click", () => {
  state.connectionSince = Date.now() - waitingDelay;
  socketRetryAt = 0;
  drawUnread("読み込み中", true);
  setOnline(false);
  restartRefresh();
});
