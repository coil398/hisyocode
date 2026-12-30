import { beforeEach, describe, expect, mock, test } from "bun:test";

// Minimal DOM and browser API shim to exercise real webapp ES modules directly in bun test.
class FakeEvent {
  constructor(type, init = {}) {
    this.type = type;
    this.bubbles = Boolean(init.bubbles);
    this.cancelable = Boolean(init.cancelable);
    this.defaultPrevented = false;
    this.target = null;
    this.currentTarget = null;
    Object.assign(this, init);
  }
  preventDefault() { this.defaultPrevented = true; }
}

class FakeClassList {
  constructor(el) { this._el = el; this._set = new Set(); }
  _syncFrom(value) {
    this._set = new Set(String(value || "").split(/\s+/).filter(Boolean));
  }
  _syncTo() {
    this._el._attrs.set("class", [...this._set].join(" "));
  }
  add(...names) { for (const n of names) if (n) this._set.add(n); this._syncTo(); }
  remove(...names) { for (const n of names) this._set.delete(n); this._syncTo(); }
  contains(name) { return this._set.has(name); }
  toggle(name, force) {
    const next = force === undefined ? !this._set.has(name) : Boolean(force);
    if (next) this._set.add(name);
    else this._set.delete(name);
    this._syncTo();
    return next;
  }
}

function makeDataset(el) {
  const toAttr = key => "data-" + String(key).replace(/[A-Z]/g, ch => "-" + ch.toLowerCase());
  const toKey = attr => attr.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
  return new Proxy({}, {
    get(_, prop) {
      if (typeof prop !== "string") return undefined;
      return el._attrs.get(toAttr(prop));
    },
    set(_, prop, value) {
      el._attrs.set(toAttr(prop), String(value));
      return true;
    },
    deleteProperty(_, prop) {
      el._attrs.delete(toAttr(prop));
      return true;
    },
    has(_, prop) {
      return typeof prop === "string" && el._attrs.has(toAttr(prop));
    },
    ownKeys() {
      return [...el._attrs.keys()].filter(k => k.startsWith("data-")).map(toKey);
    },
    getOwnPropertyDescriptor(_, prop) {
      const attr = toAttr(prop);
      if (!el._attrs.has(attr)) return undefined;
      return { configurable: true, enumerable: true, value: el._attrs.get(attr) };
    },
  });
}

function parseSimpleSelector(part) {
  const spec = { tag: null, id: null, classes: [], attrs: [], not: [], isOpen: null };
  let rest = part.trim();
  const scopeMatch = rest.match(/^:scope\s*/);
  if (scopeMatch) rest = rest.slice(scopeMatch[0].length);
  rest = rest.replace(/:not\(([^)]+)\)/g, (_, inner) => {
    spec.not.push(inner.trim());
    return "";
  });
  const tagMatch = rest.match(/^[a-zA-Z0-9_-]+/);
  if (tagMatch) {
    spec.tag = tagMatch[0].toUpperCase();
    rest = rest.slice(tagMatch[0].length);
  }
  while (rest.length) {
    if (rest.startsWith("#")) {
      const m = rest.match(/^#([a-zA-Z0-9_-]+)/);
      spec.id = m[1];
      rest = rest.slice(m[0].length);
    } else if (rest.startsWith(".")) {
      const m = rest.match(/^\.([a-zA-Z0-9_-]+)/);
      spec.classes.push(m[1]);
      rest = rest.slice(m[0].length);
    } else if (rest.startsWith("[")) {
      const end = rest.indexOf("]");
      const inner = rest.slice(1, end);
      const eq = inner.indexOf("=");
      if (eq < 0) spec.attrs.push([inner, null]);
      else spec.attrs.push([inner.slice(0, eq), inner.slice(eq + 1).replace(/^["']|["']$/g, "")]);
      rest = rest.slice(end + 1);
    } else {
      break;
    }
  }
  return spec;
}

function matchesSimple(el, raw) {
  if (!el || el.nodeType !== 1) return false;
  if (raw === "*") return true;
  const spec = parseSimpleSelector(raw);
  if (spec.tag && el.tagName !== spec.tag) return false;
  if (spec.id && el.id !== spec.id) return false;
  for (const cls of spec.classes) if (!el.classList.contains(cls)) return false;
  for (const [k, v] of spec.attrs) {
    if (!el.hasAttribute(k)) return false;
    if (v !== null && el.getAttribute(k) !== v) return false;
  }
  for (const inner of spec.not) if (matchesSelector(el, inner)) return false;
  return true;
}

function matchesChain(el, selector, scopeEl) {
  const parts = selector.trim().split(/\s+/);
  if (parts.length === 1) return matchesSimple(el, parts[0]);
  if (parts.length === 3 && parts[1] === ">") {
    const parentMatch = parts[0] === ":scope" ? el.parentElement === scopeEl : matchesSimple(el.parentElement, parts[0]);
    return parentMatch && matchesSimple(el, parts[2]);
  }
  if (!matchesSimple(el, parts[parts.length - 1])) return false;
  let curr = el.parentElement;
  for (let i = parts.length - 2; i >= 0; i -= 1) {
    const token = parts[i];
    if (token === ">") continue;
    while (curr && !(token === ":scope" ? curr === scopeEl : matchesSimple(curr, token))) {
      curr = curr.parentElement;
    }
    if (!curr) return false;
    curr = curr.parentElement;
  }
  return true;
}

function matchesSelector(el, selectorList, scopeEl) {
  return selectorList.split(",").some(sel => matchesChain(el, sel.trim(), scopeEl));
}

function collectDescendants(root, out = []) {
  for (const child of root.children) {
    out.push(child);
    collectDescendants(child, out);
  }
  return out;
}

let elementSeq = 0;

class FakeElement {
  constructor(tagName) {
    this._uid = ++elementSeq;
    this.nodeType = 1;
    this.tagName = String(tagName).toUpperCase();
    this.nodeName = this.tagName;
    this.children = [];
    this.childNodes = [];
    this.parentNode = null;
    this._attrs = new Map();
    this._listeners = new Map();
    this._text = "";
    this._style = {};
    this.style = {
      setProperty: (k, v) => { this._style[k] = v; },
      getPropertyValue: k => this._style[k] || "",
      get minHeight() { return this._minHeight || ""; },
      set minHeight(v) { this._minHeight = v; },
    };
    this.classList = new FakeClassList(this);
    this.dataset = makeDataset(this);
    this.tabIndex = 0;
    this.disabled = false;
    this.clientWidth = 390;
    this.clientHeight = 0;
    this.scrollWidth = 390;
    this.scrollHeight = 0;
    this._scrollTop = 0;
    this.scrollTopWrites = [];
    this.scrollTopClamp = true;
    this.scrollTopDropNext = false;
    this.scrollLeft = 0;
    this.offsetWidth = 0;
    this.offsetHeight = 0;
    this.naturalWidth = 0;
    this.naturalHeight = 0;
    this.width = 0;
    this.height = 0;
    this._rect = null;
    this._rectFn = null;
    this.files = [];
    this.value = "";
    this.selectedOptions = [];
    this.selectedIndex = 0;
    this.title = "";
    this.ownerDocument = null;
  }

  get id() { return this._attrs.get("id") || ""; }
  set id(v) { this._attrs.set("id", String(v)); }

  get className() { return this._attrs.get("class") || ""; }
  set className(v) { this.classList._syncFrom(v); this._attrs.set("class", String(v || "")); }

  get hidden() { return this._attrs.has("hidden"); }
  set hidden(v) {
    if (v) this._attrs.set("hidden", "");
    else this._attrs.delete("hidden");
  }

  get open() { return this._attrs.has("open"); }
  set open(v) {
    if (v) this._attrs.set("open", "");
    else this._attrs.delete("open");
  }

  get src() { return this._attrs.get("src") || ""; }
  set src(v) { this._attrs.set("src", String(v)); }

  get scrollTop() { return this._scrollTop; }
  set scrollTop(v) {
    this.scrollTopWrites.push(v);
    if (this.scrollTopDropNext) {
      this.scrollTopDropNext = false;
      return;
    }
    const max = Math.max(0, this.scrollHeight - this.clientHeight);
    this._scrollTop = this.scrollTopClamp ? Math.max(0, Math.min(max, v)) : v;
  }

  get isConnected() {
    let curr = this;
    while (curr.parentNode) curr = curr.parentNode;
    return curr === fakeDocument.documentElement;
  }

  get parentElement() { return this.parentNode?.nodeType === 1 ? this.parentNode : null; }
  get firstElementChild() { return this.children[0] || null; }
  get lastElementChild() { return this.children[this.children.length - 1] || null; }
  get childElementCount() { return this.children.length; }
  get nextElementSibling() {
    if (!this.parentNode) return null;
    const idx = this.parentNode.children.indexOf(this);
    return idx >= 0 ? this.parentNode.children[idx + 1] || null : null;
  }
  get previousSibling() {
    if (!this.parentNode) return null;
    const idx = this.parentNode.childNodes.indexOf(this);
    return idx > 0 ? this.parentNode.childNodes[idx - 1] : null;
  }
  get nextSibling() {
    if (!this.parentNode) return null;
    const idx = this.parentNode.childNodes.indexOf(this);
    return idx >= 0 ? this.parentNode.childNodes[idx + 1] || null : null;
  }

  get textContent() {
    if (this.children.length) return this.children.map(c => c.textContent).join("");
    return this._text;
  }
  set textContent(v) {
    for (const c of this.children) c.parentNode = null;
    this.children = [];
    this.childNodes = [];
    this._text = String(v ?? "");
  }

  get outerHTML() { return `<${this.tagName.toLowerCase()} class="${this.className}">${this.textContent}</${this.tagName.toLowerCase()}>`; }

  hasAttribute(k) { return this._attrs.has(k); }
  getAttribute(k) { return this._attrs.has(k) ? this._attrs.get(k) : null; }
  setAttribute(k, v) {
    this._attrs.set(k, String(v));
    if (k === "class") this.classList._syncFrom(v);
  }
  removeAttribute(k) {
    this._attrs.delete(k);
    if (k === "class") this.classList._syncFrom("");
  }
  toggleAttribute(k, force) {
    const next = force === undefined ? !this._attrs.has(k) : Boolean(force);
    if (next) this._attrs.set(k, "");
    else this._attrs.delete(k);
    return next;
  }

  _normalize(nodes) {
    return nodes.filter(n => n != null).map(n => {
      if (typeof n === "object" && n.nodeType) return n;
      const t = { nodeType: 3, data: String(n), textContent: String(n), parentNode: null };
      return t;
    });
  }

  append(...nodes) {
    for (const n of this._normalize(nodes)) {
      if (n.parentNode) n.remove?.();
      n.parentNode = this;
      this.childNodes.push(n);
      if (n.nodeType === 1) this.children.push(n);
    }
  }

  replaceChildren(...nodes) {
    for (const c of [...this.childNodes]) {
      c.parentNode = null;
    }
    this.children = [];
    this.childNodes = [];
    this._text = "";
    this.append(...nodes);
  }

  insertBefore(node, ref) {
    if (node.parentNode) node.remove?.();
    node.parentNode = this;
    if (!ref) {
      this.childNodes.push(node);
      if (node.nodeType === 1) this.children.push(node);
      return node;
    }
    const idxNode = this.childNodes.indexOf(ref);
    if (idxNode >= 0) this.childNodes.splice(idxNode, 0, node);
    else this.childNodes.push(node);
    if (node.nodeType === 1) {
      const idxEl = this.children.indexOf(ref);
      if (idxEl >= 0) this.children.splice(idxEl, 0, node);
      else this.children.push(node);
    }
    return node;
  }

  before(...nodes) {
    if (!this.parentNode) return;
    for (const n of this._normalize(nodes)) {
      this.parentNode.insertBefore(n, this);
    }
  }

  remove() {
    const p = this.parentNode;
    if (!p) return;
    p.children = p.children.filter(c => c !== this);
    p.childNodes = p.childNodes.filter(c => c !== this);
    this.parentNode = null;
  }

  matches(sel) { return matchesSelector(this, sel, this); }
  closest(sel) {
    let curr = this;
    while (curr && curr.nodeType === 1) {
      if (matchesSelector(curr, sel, curr)) return curr;
      curr = curr.parentElement;
    }
    return null;
  }
  querySelector(sel) {
    for (const d of collectDescendants(this)) {
      if (matchesSelector(d, sel, this)) return d;
    }
    return null;
  }
  querySelectorAll(sel) {
    return collectDescendants(this).filter(d => matchesSelector(d, sel, this));
  }

  addEventListener(type, fn) {
    if (!this._listeners.has(type)) this._listeners.set(type, []);
    this._listeners.get(type).push(fn);
  }
  removeEventListener(type, fn) {
    if (!this._listeners.has(type)) return;
    this._listeners.set(type, this._listeners.get(type).filter(f => f !== fn));
  }
  dispatchEvent(event) {
    event.target ||= this;
    let curr = this;
    while (curr) {
      event.currentTarget = curr;
      for (const fn of [...(curr._listeners.get(event.type) || [])]) fn(event);
      if (!event.bubbles) break;
      curr = curr.parentElement;
    }
    return !event.defaultPrevented;
  }

  getBoundingClientRect() {
    if (this._rectFn) return this._rectFn();
    if (this._rect) return { ...this._rect };
    return { top: 0, bottom: 0, left: 0, right: 0, width: this.clientWidth, height: 0 };
  }
}

class FakeDocument {
  constructor() {
    this.documentElement = new FakeElement("html");
    this.body = new FakeElement("body");
    this.documentElement.append(this.body);
    this.visibilityState = "visible";
    this.title = "";
    this._listeners = new Map();
  }
  createElement(tag) {
    const el = new FakeElement(tag);
    el.ownerDocument = this;
    return el;
  }
  createElementNS(_, tag) { return this.createElement(tag); }
  getElementById(id) {
    if (this.body.id === id) return this.body;
    return collectDescendants(this.body).find(el => el.id === id) || null;
  }
  querySelector(sel) { return this.documentElement.querySelector(sel); }
  querySelectorAll(sel) { return this.documentElement.querySelectorAll(sel); }
  addEventListener(type, fn) {
    if (!this._listeners.has(type)) this._listeners.set(type, []);
    this._listeners.get(type).push(fn);
  }
  dispatchEvent(event) {
    for (const fn of [...(this._listeners.get(event.type) || [])]) fn(event);
  }
}

const fakeDocument = new FakeDocument();
const windowListeners = new Map();
const fakeWindow = {
  document: fakeDocument,
  location: { hash: "#thread=t1", origin: "http://127.0.0.1:1234", pathname: "/" },
  addEventListener(type, fn) {
    if (!windowListeners.has(type)) windowListeners.set(type, []);
    windowListeners.get(type).push(fn);
  },
  dispatchEvent(event) {
    for (const fn of [...(windowListeners.get(event.type) || [])]) fn(event);
  },
};

const resizeObservers = [];
const intersectionObservers = [];
const rafQueue = [];

globalThis.document = fakeDocument;
globalThis.window = fakeWindow;
globalThis.Node = { ELEMENT_NODE: 1, TEXT_NODE: 3 };
globalThis.Event = FakeEvent;
globalThis.Option = class FakeOption extends FakeElement {
  constructor(text, value, defaultSelected, selected) {
    super("option");
    this.text = text;
    this.textContent = text;
    this.value = value;
    this.selected = Boolean(selected);
  }
};
globalThis.matchMedia = () => ({ matches: false, addEventListener() {} });
globalThis.getSelection = () => ({ isCollapsed: true, collapse() {} });
globalThis.getComputedStyle = () => ({ paddingLeft: "0", paddingRight: "0" });
globalThis.localStorage = {
  _map: new Map(),
  getItem(k) { return this._map.get(k) ?? null; },
  setItem(k, v) { this._map.set(k, String(v)); },
  removeItem(k) { this._map.delete(k); },
};
globalThis.requestAnimationFrame = fn => {
  rafQueue.push(fn);
  return rafQueue.length;
};
globalThis.ResizeObserver = class FakeResizeObserver {
  constructor(cb) {
    this.cb = cb;
    this.targets = new Set();
    resizeObservers.push(this);
  }
  observe(el) { this.targets.add(el); }
  unobserve(el) { this.targets.delete(el); }
  trigger(entries) { this.cb(entries); }
};
globalThis.IntersectionObserver = class FakeIntersectionObserver {
  constructor(cb, options = {}) {
    this.cb = cb;
    this.options = options;
    this.targets = new Set();
    intersectionObservers.push(this);
  }
  observe(el) { this.targets.add(el); }
  unobserve(el) { this.targets.delete(el); }
  trigger(entries) { this.cb(entries); }
};
globalThis.MutationObserver = class FakeMutationObserver {
  constructor(cb) { this.cb = cb; }
  observe() {}
};

function flushRaf() {
  const batch = rafQueue.splice(0, rafQueue.length);
  for (const fn of batch) fn(performance.now());
}

function buildConversationDom() {
  fakeDocument.body.replaceChildren();
  const make = (tag, id, cls) => {
    const el = fakeDocument.createElement(tag);
    if (id) el.id = id;
    if (cls) el.className = cls;
    return el;
  };
  const conversation = make("section", "conversation");
  const header = make("header");
  const title = make("h1", "title");
  const context = make("p", "context");
  const status = make("span", "thread-status");
  const menu = make("button", "thread-menu");
  const progress = make("div", "phone-progress", "phone-progress");
  const transcript = make("div", "transcript", "transcript");
  const older = make("div", "older");
  const turns = make("div", "turns");
  const approvals = make("div", "approvals");
  const outbox = make("div", "outbox");
  const queue = make("div", "queue");
  const activity = make("div", "activity");
  const activityLabel = make("span", "activity-label");
  activity.append(activityLabel);
  transcript.append(older, turns, approvals, outbox, queue, activity);
  const latest = make("button", "latest");
  latest.hidden = true;
  const pending = make("div", "pending");
  const compose = make("form", "compose");
  const prompt = make("div", "prompt");
  const photos = make("input", "photos");
  const photoButton = make("button", "photo-button");
  const photoCount = make("span", null, "photo-count");
  photoButton.append(photoCount);
  const chooseModel = make("button", "choose-model");
  const send = make("button", "send");
  const interrupt = make("button", "interrupt");
  const permLabel = make("label", "thread-permission-label", "pick");
  const permValue = make("span", null, "pick-value");
  const permSelect = make("select", "thread-permission");
  permLabel.append(permValue, permSelect);
  compose.append(prompt, photos, photoButton, chooseModel, send, interrupt, permLabel);
  const error = make("div", "error");
  error.hidden = true;
  conversation.append(header, title, context, status, menu, progress, transcript, latest, pending, compose, error);
  fakeDocument.body.append(conversation);
  return { conversation, transcript, turns, older, latest, progress, approvals, outbox, queue, activity };
}

buildConversationDom();

// Mock sibling modules outside the unit under test while keeping real dom/session/scroll/images/turns/conversation.
let rpcHandler = async () => ({ turns: [], totalTurns: 0 });
const rpcCalls = [];
const unreachableError = new Error("unreachable");
mock.module("../webapp/connection.js", () => ({
  handleError: () => {},
  isBusy: () => false,
  unreachable: unreachableError,
  rpc: (method, params) => {
    rpcCalls.push({ method, params });
    return rpcHandler(method, params);
  },
}));
mock.module("../webapp/list.js", () => ({
  sidebarThreads: () => [],
}));
mock.module("../webapp/approvals.js", () => ({
  drawApprovals: () => {},
  drawQueue: () => {},
}));
mock.module("../webapp/outbox.js", () => ({
  settleOutbox: () => {},
  queueSend: () => {},
}));
mock.module("../webapp/composer.js", () => ({
  updateComposer: () => {},
  focusPromptEnd: () => {},
  insertPrompt: () => {},
}));
mock.module("../webapp/route.js", () => ({
  heading: () => {},
  restartRefresh: () => {},
}));
mock.module("../webapp/diff.js", () => ({
  showDiff: () => {},
}));
mock.module("../webapp/launch.js", () => ({
  openLaunch: () => {},
}));
mock.module("../webapp/views.js", () => ({
  openFile: () => {},
}));
mock.module("../webapp/markdown.js", () => ({
  copyText: async () => true,
  markdownMessage: text => {
    const node = fakeDocument.createElement("div");
    node.className = "message assistant";
    for (const part of String(text || "").split("\n\n").filter(Boolean)) {
      const p = fakeDocument.createElement("p");
      p.textContent = part;
      node.append(p);
    }
    return node;
  },
}));

const { state } = await import("../webapp/session.js");
const scrollMod = await import("../webapp/scroll.js");
const imagesMod = await import("../webapp/images.js");
const turnsMod = await import("../webapp/turns.js");
const convMod = await import("../webapp/conversation.js");

const makeTurn = (index, text, opts = {}) => {
  const turn = {
    index,
    items: opts.items || [{ kind: "assistant", text: text ?? `turn ${index}` }],
  };
  if (opts.part !== undefined) turn.part = opts.part;
  if (opts.continues !== undefined) turn.continues = opts.continues;
  if (opts.work_logs) turn.work_logs = opts.work_logs;
  return turn;
};

const makeDetail = (turns, totalTurns, opts = {}) => ({
  thread: {
    key: opts.key || "codex/t1",
    threadId: opts.threadId || "t1",
    provider: "codex",
    title: "Test",
    status: opts.status || "completed",
    unread: false,
  },
  turns,
  totalTurns,
  approvals: [],
  queue: [],
  canSend: true,
  canInterrupt: false,
  supportsImages: false,
  model: "gpt",
  observed: opts.observed || { rev: 1 },
  progress: opts.progress || null,
  limits: opts.limits || [],
  sleeping: opts.sleeping || null,
});

function setupScrollMetrics(scroll, { clientHeight = 600, scrollHeight = 2000, scrollTop = 400, top = 100 } = {}) {
  scroll.clientHeight = clientHeight;
  scroll.scrollHeight = scrollHeight;
  scroll._scrollTop = scrollTop;
  scroll._rect = { top, bottom: top + clientHeight, left: 0, right: 390, width: 390, height: clientHeight };
  scroll.scrollTopWrites = [];
}

function assignVerticalLayout(turnsContainer, scroll, heights, startTop = null) {
  let y = (startTop ?? (scroll.getBoundingClientRect().top - scroll.scrollTop));
  for (const turn of turnsContainer.children) {
    const h = typeof heights === "function" ? heights(turn) : (heights[turn.dataset.index] ?? 100);
    const turnTop = y;
    const turnBottom = turnTop + h;
    turn._rect = { top: turnTop, bottom: turnBottom, left: 0, right: 390, width: 390, height: h };
    const kids = turn.children.filter(c => !c.classList.contains("message-actions"));
    const childH = kids.length ? h / kids.length : h;
    let cy = turnTop;
    for (const kid of kids) {
      kid._rect = { top: cy, bottom: cy + childH, left: 0, right: 390, width: 390, height: childH };
      if (kid.classList.contains("assistant")) {
        const subKids = kid.children.filter(c => !c.classList.contains("message-actions"));
        const subH = subKids.length ? childH / subKids.length : childH;
        let sy = cy;
        for (const sub of subKids) {
          sub._rect = { top: sy, bottom: sy + subH, left: 0, right: 390, width: 390, height: subH };
          sy += subH;
        }
      }
      cy += childH;
    }
    y = turnBottom;
  }
}

function makeDeferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

beforeEach(() => {
  rafQueue.length = 0;
  rpcCalls.length = 0;
  rpcHandler = async () => ({ turns: [], totalTurns: 0 });
  const dom = buildConversationDom();
  setupScrollMetrics(dom.transcript, { clientHeight: 600, scrollHeight: 2000, scrollTop: 400, top: 100 });
  state.connected = true;
  state.online = true;
  state.route = "#thread=t1";
  state.target = { key: "codex/t1", threadId: "t1" };
  state.detail = null;
  state.earlier = [];
  state.frozenTurns = null;
  state.reachedStart = false;
  state.marked = null;
  state.following = true;
  state.outbox = [];
  convMod.resetTranscriptScroll();
  // Re-attach conversation listeners are bound to the initial #transcript element;
  // keep tests using the live #transcript only when needed via direct restore helper.
});

describe("applyDetail history continuity, frozenTurns, and bridgeGap", () => {
  test("completed Turn N -> Turn N+1 (part undefined normalized to 0) keeps Turn N in earlier", () => {
    const t0 = makeTurn(0, "zero"); // part omitted (undefined)
    const t1 = makeTurn(1, "one");
    convMod.applyDetail(makeDetail([t0], 1, { status: "completed" }), false);
    state.following = false;
    convMod.applyDetail(makeDetail([t1], 2, { status: "running" }), false);

    expect(state.frozenTurns).toBeNull();
    expect(state.earlier.map(t => t.index)).toEqual([0]);
    expect(state.detail.turns.map(t => t.index)).toEqual([1]);
    expect(rpcCalls.filter(c => c.method === "phone.detail").length).toBe(0);
  });

  test("continues:true part 0 -> part 1 keeps part 0 in earlier without bridging", () => {
    const t0p0 = makeTurn(0, "part0", { continues: true });
    const t0p1 = makeTurn(0, "part1", { part: 1 });
    convMod.applyDetail(makeDetail([t0p0], 1, { status: "running" }), false);
    state.following = false;
    convMod.applyDetail(makeDetail([t0p1], 1, { status: "running" }), false);

    expect(state.frozenTurns).toBeNull();
    expect(state.earlier.map(t => `${t.index}:${t.part || 0}`)).toEqual(["0:0"]);
    expect(state.detail.turns.map(t => `${t.index}:${t.part || 0}`)).toEqual(["0:1"]);
  });

  test("active Turn N -> Turn N+1 freezes history and bridges via RPC (final Turn N wins)", async () => {
    const t0 = makeTurn(0, "zero");
    const t1Draft = makeTurn(1, "one draft");
    const t1Final = makeTurn(1, "one final");
    const t2 = makeTurn(2, "two");
    const bridge = makeDeferred();
    rpcHandler = (method, params) => {
      if (method === "phone.detail" && params.before === 2 && params.beforePart === 0) return bridge.promise;
      return Promise.resolve({ turns: [], totalTurns: 3 });
    };

    convMod.applyDetail(makeDetail([t0], 1, { status: "completed" }), false);
    state.following = false;
    convMod.applyDetail(makeDetail([t1Draft], 2, { status: "running" }), false);
    expect(state.earlier.map(t => t.index)).toEqual([0]);

    // Turn 1 was running when polled, then jumped directly to Turn 2.
    convMod.applyDetail(makeDetail([t2], 3, { status: "running" }), true);
    expect(state.frozenTurns?.map(t => t.index)).toEqual([0, 1]);
    expect(state.frozenTurns[1].items[0].text).toBe("one draft");
    expect(rpcCalls.some(c => c.method === "phone.detail" && c.params.before === 2 && c.params.beforePart === 0)).toBe(true);

    bridge.resolve({ turns: [t1Final], totalTurns: 3 });
    await Promise.resolve();
    await Promise.resolve();

    expect(state.frozenTurns).toBeNull();
    expect(state.earlier.map(t => `${t.index}:${t.items[0].text}`)).toEqual(["0:zero", "1:one final"]);
  });

  test("continues:false part 0 -> part 1 freezes history and bridges beforePart:1", async () => {
    const p0 = makeTurn(4, "p0", { continues: false });
    const p0Fixed = makeTurn(4, "p0 fixed", { continues: true });
    const p1 = makeTurn(4, "p1", { part: 1 });
    rpcHandler = async (method, params) => {
      expect(method).toBe("phone.detail");
      expect(params.before).toBe(4);
      expect(params.beforePart).toBe(1);
      return { turns: [p0Fixed], totalTurns: 5 };
    };

    convMod.applyDetail(makeDetail([p0], 5, { status: "completed" }), false);
    state.following = false;
    convMod.applyDetail(makeDetail([p1], 5, { status: "running" }), true);
    expect(state.frozenTurns?.map(t => `${t.index}:${t.part || 0}`)).toEqual(["4:0"]);

    await new Promise(r => setTimeout(r, 0));
    expect(state.frozenTurns).toBeNull();
    expect(state.earlier[0].items[0].text).toBe("p0 fixed");
  });

  test("2-turn jump (Turn 5 -> Turn 7) bridges Turn 6 cleanly when Turn 5 was finalized", async () => {
    const t5 = makeTurn(5, "five");
    const t6 = makeTurn(6, "six");
    const t7 = makeTurn(7, "seven");
    rpcHandler = async () => ({ turns: [t6], totalTurns: 8 });

    convMod.applyDetail(makeDetail([t5], 6, { status: "completed" }), false);
    state.following = false;
    convMod.applyDetail(makeDetail([t7], 8, { status: "running" }), true);
    expect(state.frozenTurns?.map(t => t.index)).toEqual([5]);

    await new Promise(r => setTimeout(r, 0));
    expect(state.frozenTurns).toBeNull();
    expect(state.earlier.map(t => t.index)).toEqual([5, 6]);
  });

  test("large unbridgeable jump (>25 turns) stays frozen without hammering RPC, then unfreezes via jumpToLatest", async () => {
    const t5 = makeTurn(5, "five");
    const t40 = makeTurn(40, "forty");
    const t41 = makeTurn(41, "forty-one");
    let bridgeCount = 0;
    rpcHandler = async method => {
      if (method === "phone.detail") {
        bridgeCount += 1;
        return { turns: [makeTurn(38, "38"), makeTurn(39, "39")], totalTurns: 41 };
      }
      return {};
    };

    convMod.applyDetail(makeDetail([t5], 6, { status: "completed" }), false);
    state.following = false;
    convMod.applyDetail(makeDetail([t40], 41, { status: "running" }), true);
    await new Promise(r => setTimeout(r, 0));
    expect(bridgeCount).toBe(1);
    expect(state.frozenTurns?.map(t => t.index)).toEqual([5]);

    // Subsequent poll must not retry bridge RPC.
    convMod.applyDetail(makeDetail([t41], 42, { status: "running" }), true);
    await new Promise(r => setTimeout(r, 0));
    expect(bridgeCount).toBe(1);
    expect(state.frozenTurns?.map(t => t.index)).toEqual([5]);

    convMod.jumpToLatest();
    expect(state.following).toBe(true);
    expect(state.frozenTurns).toBeNull();
    expect(state.earlier).toEqual([]);
    expect(document.getElementById("turns").children.map(n => n.dataset.index)).toEqual(["41:0"]);
  });

  test("bridgeGap retries when detail.turns[0] advances while bridging instead of dropping intermediate turn", async () => {
    const t1 = makeTurn(1, "one");
    const t2 = makeTurn(2, "two");
    const t3 = makeTurn(3, "three");
    const t4 = makeTurn(4, "four");
    const firstBridge = makeDeferred();
    const calls = [];
    rpcHandler = (method, params) => {
      if (method === "phone.detail") {
        calls.push(params.before);
        if (params.before === 3) return firstBridge.promise;
        if (params.before === 4) return Promise.resolve({ turns: [t1, t2, t3], totalTurns: 5 });
      }
      return Promise.resolve({});
    };

    convMod.applyDetail(makeDetail([t1], 2, { status: "running" }), false);
    state.following = false;
    convMod.applyDetail(makeDetail([t3], 4, { status: "running" }), true);
    // Live poll jumps again while bridge for before:3 is still pending.
    convMod.applyDetail(makeDetail([t4], 5, { status: "running" }), true);
    firstBridge.resolve({ turns: [t1, t2], totalTurns: 4 });
    await new Promise(r => setTimeout(r, 10));

    expect(calls).toEqual([3, 4]);
    expect(state.frozenTurns).toBeNull();
    expect(state.earlier.map(t => t.index)).toEqual([1, 2, 3]);
  });

  test("revert trims earlier when reading history and clears earlier when following", () => {
    const t0 = makeTurn(0, "0");
    const t1 = makeTurn(1, "1");
    const t2 = makeTurn(2, "2");
    convMod.applyDetail(makeDetail([t2], 3, { status: "completed" }), false);
    state.earlier = [t0, t1];
    state.following = false;
    // Revert to 2 turns, showing turn 1.
    convMod.applyDetail(makeDetail([t1], 2, { status: "completed" }), false);
    expect(state.earlier.map(t => t.index)).toEqual([0]);

    state.following = true;
    state.earlier = [t0];
    convMod.applyDetail(makeDetail([t0], 1, { status: "completed" }), false);
    expect(state.earlier).toEqual([]);
  });

  test("metadata-only poll does not redraw turns and preserves open phone-limits", () => {
    const t0 = makeTurn(0, "0");
    const limits = [{ label: "5h", remainingPercent: 80, resetsAtMs: null }];
    convMod.applyDetail(makeDetail([t0], 1, { limits, observed: { rev: 1 } }), false);
    const turnsEl = document.getElementById("turns");
    const firstTurnNode = turnsEl.children[0];
    const progressEl = document.getElementById("phone-progress");
    const details = progressEl.querySelector("details.phone-limits");
    expect(details).not.toBeNull();
    details.open = true;

    // Metadata change (observed only) must not replace turns or reset details.
    convMod.applyDetail(makeDetail([t0], 1, { limits, observed: { rev: 2 } }), false);
    expect(turnsEl.children[0]).toBe(firstTurnNode);

    // Limits change re-renders progress but preserves open state.
    convMod.applyDetail(makeDetail([t0], 1, {
      limits: [{ label: "5h", remainingPercent: 75, resetsAtMs: null }],
      observed: { rev: 3 },
    }), false);
    expect(progressEl.querySelector("details.phone-limits").open).toBe(true);
  });

  test("before:0 header update does not poison turnsStatus (following clears draft; paused bridges final)", async () => {
    const t1Draft = makeTurn(1, "one draft");
    const t1Final = makeTurn(1, "one final");
    const t2 = makeTurn(2, "two");

    // Case 1: following === true must clear unconfirmed Turn 1 draft instead of committing it to earlier.
    const cached1 = makeDetail([t1Draft], 2, { status: "running" });
    convMod.applyDetail(cached1, false);
    const header1 = makeDetail([], 0, { status: "completed" });
    convMod.applyDetail({ ...header1, turns: cached1.turns, totalTurns: cached1.totalTurns }, false);
    expect(state.detail.thread.status).toBe("completed");
    convMod.applyDetail(makeDetail([t2], 3, { status: "completed" }), true);
    expect(state.following).toBe(true);
    expect(state.earlier).toEqual([]);
    expect(state.frozenTurns).toBeNull();

    // Case 2: following === false must freeze Turn 1 draft and bridge to Turn 1 final.
    convMod.resetTranscriptScroll();
    state.detail = null;
    state.earlier = [];
    state.following = true;
    rpcCalls.length = 0;
    const bridge = makeDeferred();
    rpcHandler = (method, params) => {
      if (method === "phone.detail" && params.before === 2 && params.beforePart === 0) return bridge.promise;
      return Promise.resolve({ turns: [], totalTurns: 3 });
    };
    const cached2 = makeDetail([t1Draft], 2, { status: "running" });
    convMod.applyDetail(cached2, false);
    state.following = false;
    const header2 = makeDetail([], 0, { status: "completed" });
    convMod.applyDetail({ ...header2, turns: cached2.turns, totalTurns: cached2.totalTurns }, false);
    expect(state.detail.thread.status).toBe("completed");
    convMod.applyDetail(makeDetail([t2], 3, { status: "completed" }), true);
    expect(state.frozenTurns?.map(t => t.items[0].text)).toEqual(["one draft"]);
    expect(rpcCalls.some(c => c.method === "phone.detail" && c.params.before === 2 && c.params.beforePart === 0)).toBe(true);

    bridge.resolve({ turns: [t1Final], totalTurns: 3 });
    await new Promise(r => setTimeout(r, 10));
    expect(state.frozenTurns).toBeNull();
    expect(state.earlier.map(t => t.items[0].text)).toEqual(["one final"]);
  });

  test("bridgeGap filters turns older than frozenTurns[0] and waits for touching/scrollTop < 0", async () => {
    const dom = buildConversationDom();
    const scroll = dom.transcript;
    scroll.scrollTopClamp = false;
    setupScrollMetrics(scroll, { clientHeight: 400, scrollHeight: 4000, scrollTop: 900, top: 0 });
    const convFresh = await import("../webapp/conversation.js?bridge-settle=1");
    const t29Draft = makeTurn(29, "29 draft");
    const t30 = makeTurn(30, "30");
    const bridge = makeDeferred();
    const page25 = [];
    for (let i = 5; i <= 28; i += 1) page25.push(makeTurn(i, String(i)));
    page25.push(makeTurn(29, "29 final"));
    rpcHandler = (method, params) => {
      if (method === "phone.detail" && params.before === 30) return bridge.promise;
      return Promise.resolve({ turns: [], totalTurns: 31 });
    };

    convFresh.applyDetail(makeDetail([t29Draft], 30, { status: "running" }), false);
    state.following = false;
    scroll.dispatchEvent(new FakeEvent("touchstart", { touches: [{}] }));
    convFresh.applyDetail(makeDetail([t30], 31, { status: "running" }), true);
    expect(state.frozenTurns?.map(t => t.index)).toEqual([29]);

    bridge.resolve({ turns: page25, totalTurns: 31 });
    await new Promise(r => setTimeout(r, 80));
    // Still touching: bridge result must wait before mutating earlier / drawing.
    expect(state.frozenTurns?.map(t => t.items[0].text)).toEqual(["29 draft"]);
    expect(state.earlier).toEqual([]);

    // End touch while bouncing (scrollTop < 0): must keep waiting.
    scroll._scrollTop = -25;
    scroll.dispatchEvent(new FakeEvent("touchend", { touches: [] }));
    await new Promise(r => setTimeout(r, 80));
    expect(state.frozenTurns?.map(t => t.items[0].text)).toEqual(["29 draft"]);

    // Release bounce: merges only >= frozenTurns[0] (Turn 29 final), not Turns 5..28.
    scroll._scrollTop = 900;
    await new Promise(r => setTimeout(r, 120));
    expect(state.frozenTurns).toBeNull();
    expect(state.earlier.map(t => `${t.index}:${t.items[0].text}`)).toEqual(["29:29 final"]);
    expect(rpcCalls.filter(c => c.method === "phone.detail").length).toBe(1);
    convFresh.resetTranscriptScroll();
  });

  test("bridgeGap backs off 5s on unreachable and retries; permanent error stops retrying", async () => {
    const t1Draft = makeTurn(1, "one draft");
    const t1Final = makeTurn(1, "one final");
    const t2 = makeTurn(2, "two");
    const t3 = makeTurn(3, "three");
    const t4 = makeTurn(4, "four");
    let bridgeCalls = 0;
    let mode = "unreachable";
    rpcHandler = (method, params) => {
      if (method === "phone.detail") {
        bridgeCalls += 1;
        if (mode === "unreachable") return Promise.reject(unreachableError);
        if (mode === "permanent") return Promise.reject(new Error("bad request"));
        return Promise.resolve({ turns: [t1Final, t2], totalTurns: 5 });
      }
      return Promise.resolve({});
    };

    convMod.applyDetail(makeDetail([t1Draft], 2, { status: "running" }), false);
    state.following = false;
    convMod.applyDetail(makeDetail([t2], 3, { status: "running" }), true);
    await new Promise(r => setTimeout(r, 10));
    expect(bridgeCalls).toBe(1);
    expect(state.frozenTurns?.map(t => t.index)).toEqual([1]);

    // Within 5s backoff, subsequent poll must not retry.
    convMod.applyDetail(makeDetail([t3], 4, { status: "running" }), true);
    await new Promise(r => setTimeout(r, 10));
    expect(bridgeCalls).toBe(1);

    const realNow = Date.now;
    try {
      Date.now = () => realNow() + 5001;
      mode = "ok";
      convMod.applyDetail(makeDetail([t3], 4, { status: "running" }), true);
      await new Promise(r => setTimeout(r, 10));
    } finally {
      Date.now = realNow;
    }
    expect(bridgeCalls).toBe(2);
    expect(state.frozenTurns).toBeNull();
    expect(state.earlier.map(t => `${t.index}:${t.items[0].text}`)).toEqual(["1:one final", "2:two"]);

    // Non-transient error permanently stops retrying for that freeze.
    convMod.resetTranscriptScroll();
    state.detail = null;
    state.earlier = [];
    state.following = true;
    bridgeCalls = 0;
    mode = "permanent";
    convMod.applyDetail(makeDetail([t1Draft], 2, { status: "running" }), false);
    state.following = false;
    convMod.applyDetail(makeDetail([t2], 3, { status: "running" }), true);
    await new Promise(r => setTimeout(r, 10));
    expect(bridgeCalls).toBe(1);
    try {
      Date.now = () => realNow() + 10000;
      convMod.applyDetail(makeDetail([t4], 5, { status: "running" }), true);
      await new Promise(r => setTimeout(r, 10));
    } finally {
      Date.now = realNow;
    }
    expect(bridgeCalls).toBe(1);
    expect(state.frozenTurns?.map(t => t.index)).toEqual([1]);
  });

  test("frozenTurns does not apply live running status onto frozen older turn", () => {
    const t0 = makeTurn(0, "zero");
    const t2 = makeTurn(2, "two");
    rpcHandler = () => makeDeferred().promise;
    convMod.applyDetail(makeDetail([t0], 1, { status: "completed" }), false);
    state.following = false;
    convMod.applyDetail(makeDetail([t2], 3, { status: "running" }), true);
    expect(state.frozenTurns).not.toBeNull();
    turnsMod.drawTurns();
    const block = document.getElementById("turns").children[0];
    expect(block.dataset.index).toBe("0:0");
    const parsed = JSON.parse(block.dataset.content);
    // [items, work_logs, work_log_times, running, active, stopped, activityText]
    expect(parsed[3]).toBe(false);
    expect(parsed[4]).toBe(false);
  });
});

describe("preserveTranscript multi-stage anchor and setScrollTop guard", () => {
  test("leaf disconnected falls back to item/turn key and skips write when |delta| < 0.5", () => {
    const scroll = document.getElementById("transcript");
    const turnsEl = document.getElementById("turns");
    state.detail = makeDetail([makeTurn(0, "p1\n\np2")], 1);
    state.following = false;
    turnsMod.drawTurns();
    setupScrollMetrics(scroll, { clientHeight: 400, scrollHeight: 1600, scrollTop: 300, top: 100 });
    assignVerticalLayout(turnsEl, scroll, { "0:0": 200 }, 100);
    const turnNode = turnsEl.children[0];
    const itemNode = turnNode.querySelector(".message.assistant");
    itemNode.dataset.item = "0";
    // Make first leaf visible inside scroller top (100).
    const firstLeaf = itemNode.children[0];
    firstLeaf._rect = { top: 120, bottom: 200, left: 0, right: 390, width: 390, height: 80 };
    itemNode._rect = { top: 120, bottom: 300, left: 0, right: 390, width: 390, height: 180 };
    turnNode._rect = { top: 120, bottom: 320, left: 0, right: 390, width: 390, height: 200 };

    // Small shift < 0.5px must not write scrollTop.
    convMod.preserveTranscript(() => {
      firstLeaf._rect = { top: 120.4, bottom: 200.4, left: 0, right: 390, width: 390, height: 80 };
    });
    expect(scroll.scrollTopWrites.length).toBe(0);
    firstLeaf._rect = { top: 120, bottom: 200, left: 0, right: 390, width: 390, height: 80 };

    // Replace leaf and item completely; turn stays with same data-index and shifts +60px.
    convMod.preserveTranscript(() => {
      const replacementTurn = fakeDocument.createElement("div");
      replacementTurn.className = "turn";
      replacementTurn.dataset.index = "0:0";
      replacementTurn._rect = { top: 180, bottom: 380, left: 0, right: 390, width: 390, height: 200 };
      const replacementItem = fakeDocument.createElement("div");
      replacementItem.className = "message assistant";
      replacementItem.dataset.item = "0";
      replacementItem._rect = { top: 180, bottom: 360, left: 0, right: 390, width: 390, height: 180 };
      const replacementLeaf = fakeDocument.createElement("p");
      replacementLeaf._rect = { top: 180, bottom: 260, left: 0, right: 390, width: 390, height: 80 };
      replacementItem.append(replacementLeaf);
      replacementTurn.append(replacementItem);
      turnsEl.replaceChildren(replacementTurn);
    });
    expect(scroll.scrollTopWrites).toEqual([360]);
    expect(scroll.scrollTop).toBe(360);
  });

  test("falls back to #activity when #turns has no element below scrollerTop and skips empty fallback on restore", () => {
    const scroll = document.getElementById("transcript");
    const activity = document.getElementById("activity");
    state.detail = makeDetail([], 0);
    state.following = false;
    setupScrollMetrics(scroll, { clientHeight: 400, scrollHeight: 1000, scrollTop: 200, top: 100 });
    activity.hidden = false;
    activity._rect = { top: 140, bottom: 180, left: 0, right: 390, width: 390, height: 40 };

    convMod.preserveTranscript(() => {
      activity._rect = { top: 190, bottom: 230, left: 0, right: 390, width: 390, height: 40 };
    });
    expect(scroll.scrollTopWrites).toEqual([250]);

    scroll.scrollTopWrites = [];
    convMod.preserveTranscript(() => {
      activity.replaceChildren();
      activity._rect = { top: 240, bottom: 280, left: 0, right: 390, width: 390, height: 40 };
    });
    expect(scroll.scrollTopWrites).toEqual([]);
  });

  test("setScrollTop records expectedScrollTop only when actual changes", () => {
    const scroll = document.getElementById("transcript");
    setupScrollMetrics(scroll, { clientHeight: 400, scrollHeight: 1000, scrollTop: 200, top: 100 });
    convMod.setScrollTop(scroll, 200);
    expect(scroll.scrollTop).toBe(200);

    convMod.setScrollTop(scroll, 350);
    expect(scroll.scrollTop).toBe(350);
  });
});

describe("directional state.following and scroll guard (live #transcript listener)", () => {
  // Reuse the single transcript node bound at module load time for listener tests.
  test("ignores hidden/zero-height, programmatic scroll, clamp shrink, and keyboard expand; unfreezes on user scroll to bottom", async () => {
    // Re-run module listeners in an isolated fresh DOM import via query string cache-bust.
    const dom = buildConversationDom();
    const scroll = dom.transcript;
    setupScrollMetrics(scroll, { clientHeight: 600, scrollHeight: 2000, scrollTop: 1400, top: 0 });
    const convFresh = await import("../webapp/conversation.js?listeners-test=1");
    state.detail = makeDetail([makeTurn(0, "zero")], 1);
    state.following = true;

    // 1. Programmatic setScrollTop to 1400 (from 1200) -> subsequent scroll event ignored.
    scroll._scrollTop = 1200;
    convFresh.setScrollTop(scroll, 1400);
    scroll.dispatchEvent(new FakeEvent("scroll"));
    expect(state.following).toBe(true);

    // 2. Hidden conversation -> ignored.
    dom.conversation.hidden = true;
    scroll._scrollTop = 100;
    scroll.dispatchEvent(new FakeEvent("scroll"));
    expect(state.following).toBe(true);
    dom.conversation.hidden = false;

    // 3. Keyboard shrink increases gap without upward scroll -> following stays true.
    scroll._scrollTop = 1400;
    convFresh.setScrollTop(scroll, 1400); // sync lastKnownScrollTop = 1400
    scroll.clientHeight = 300; // gap becomes 2000 - 300 - 1400 = 300 > 24, currentTop === previousTop
    scroll.dispatchEvent(new FakeEvent("scroll"));
    expect(state.following).toBe(true);

    // 4. User scrolls upward (currentTop < previousTop && gap > 24) -> following becomes false.
    scroll.clientHeight = 600;
    scroll._scrollTop = 1000;
    scroll.dispatchEvent(new FakeEvent("scroll"));
    expect(state.following).toBe(false);
    expect(dom.latest.hidden).toBe(false);

    // 5. Content shrink / clamp brings gap <= 24 without downward scroll -> following MUST stay false.
    scroll.scrollHeight = 1600; // gap = 1600 - 600 - 1000 = 0
    scroll.dispatchEvent(new FakeEvent("scroll"));
    expect(state.following).toBe(false);

    // 6. User scrolls downward to bottom (currentTop > previousTop && gap <= 24) -> following=true & unfreezeTurns.
    state.frozenTurns = [makeTurn(0, "frozen")];
    state.earlier = [makeTurn(0, "earlier")];
    state.detail = makeDetail([makeTurn(5, "live")], 6);
    scroll.scrollHeight = 2000;
    scroll._scrollTop = 1390; // > 1000 and gap = 10 <= 24
    scroll.dispatchEvent(new FakeEvent("scroll"));
    expect(state.following).toBe(true);
    expect(state.frozenTurns).toBeNull();
    expect(state.earlier).toEqual([]);
    expect(dom.latest.hidden).toBe(true);
  });
});

describe("scroll.js, images.js, and turns.js integrations", () => {
  test("scroll.js ResizeObserver calls preserver only when data-overflow actually flips", () => {
    const calls = [];
    scrollMod.setScrollPreserver((frame, update) => {
      calls.push(frame);
      return update();
    });
    const scroll = document.getElementById("transcript");
    const pre = fakeDocument.createElement("pre");
    pre.clientWidth = 300;
    pre.scrollWidth = 300;
    const frame = scrollMod.scrollX(pre, "コード");
    scroll.append(frame);
    const ro = resizeObservers[0];

    // No overflow initially (undefined -> false): preserver MUST NOT run.
    ro.trigger([{ target: pre }]);
    flushRaf();
    expect(calls.length).toBe(0);
    expect(frame.hasAttribute("data-overflow")).toBe(false);

    // Width shrinks so content overflows (false -> true): preserver MUST run once.
    pre.scrollWidth = 500;
    ro.trigger([{ target: pre }]);
    flushRaf();
    expect(calls.length).toBe(1);
    expect(frame.hasAttribute("data-overflow")).toBe(true);

    // Another resize while still overflowing (true -> true): preserver MUST NOT run.
    pre.scrollWidth = 600;
    ro.trigger([{ target: pre }]);
    flushRaf();
    expect(calls.length).toBe(1);
  });

  test("images.js sets rootMargin 800px 0px, saves/clears minHeight, and wraps load/error in preserver", () => {
    const io = intersectionObservers.find(o => o.options.rootMargin === "800px 0px");
    expect(io).toBeDefined();
    const preserved = [];
    imagesMod.setImagePreserver((thumb, update) => {
      preserved.push(thumb);
      return update();
    });
    const scroll = document.getElementById("transcript");
    const id = "a".repeat(64);
    const grid = imagesMod.gallery([{ id, label: "shot", name: "shot.png" }]);
    scroll.append(grid);
    const thumb = grid.children[0];
    const img = thumb.querySelector("img");
    thumb._rect = { top: 0, bottom: 180, left: 0, right: 300, width: 300, height: 180 };

    // Intersecting sets src.
    io.trigger([{ target: thumb, isIntersecting: true }]);
    expect(img.getAttribute("src")).toBe("/phone/thumbnail/" + id);

    // Load wraps update in imagePreserver and marks ready.
    img.naturalWidth = 640;
    img.naturalHeight = 360;
    img.dispatchEvent(new FakeEvent("load"));
    expect(preserved.length).toBe(1);
    expect(thumb.dataset.state).toBe("ready");
    expect(thumb.style.minHeight).toBe("");

    // Leaving view preserves rendered height in minHeight before removing src.
    io.trigger([{ target: thumb, isIntersecting: false }]);
    expect(thumb.style.minHeight).toBe("180px");
    expect(img.hasAttribute("src")).toBe(false);

    // Re-entering and loading clears minHeight.
    io.trigger([{ target: thumb, isIntersecting: true }]);
    img.dispatchEvent(new FakeEvent("load"));
    expect(preserved.length).toBe(2);
    expect(thumb.style.minHeight).toBe("");
  });

  test("turns.js preserves open work-entry node on update, syncs scroll-x on redrawn turns, and computes #older", () => {
    const turnsEl = document.getElementById("turns");
    const older = document.getElementById("older");
    state.detail = makeDetail([
      makeTurn(2, null, {
        items: [
          { kind: "user", text: "run" },
          { kind: "command", arguments: "echo hi", detail: "hi" },
        ],
        work_logs: { 1: "1 件の作業" },
      }),
    ], 3);
    turnsMod.drawTurns();
    expect(older.hidden).toBe(false);
    const group = turnsEl.querySelector("details.work");
    const entry = turnsEl.querySelector("details.work-entry");
    group.open = true;
    entry.open = true;
    const pre = entry.querySelectorAll(".scroll-x-view")[1];
    expect(pre).not.toBeNull();
    pre.clientWidth = 200;
    pre.scrollWidth = 500;

    // Update output of same tool index while open.
    state.detail = makeDetail([
      makeTurn(2, null, {
        items: [
          { kind: "user", text: "run" },
          { kind: "command", arguments: "echo hi", detail: "hi\nmore output" },
        ],
        work_logs: { 1: "1 件の作業" },
      }),
    ], 3);
    turnsMod.drawTurns();
    expect(turnsEl.querySelector("details.work")).toBe(group);
    expect(turnsEl.querySelector("details.work-entry")).toBe(entry);
    expect(entry.isConnected).toBe(true);
    expect(entry.open).toBe(true);
    expect(group.open).toBe(true);
    expect(pre.textContent).toBe("hi\nmore output");
    // Synchronous syncScroll toggled data-overflow immediately.
    expect(pre.parentElement.hasAttribute("data-overflow")).toBe(true);

    // #older hides at reachedStart or index 0 part 0.
    state.reachedStart = true;
    turnsMod.drawTurns();
    expect(older.hidden).toBe(true);
    state.reachedStart = false;
    state.detail = makeDetail([makeTurn(0, "start")], 1);
    turnsMod.drawTurns();
    expect(older.hidden).toBe(true);
  });

  test("turns.js click handler adjusts scrollTop when collapsing actions above clicked message", async () => {
    const dom = buildConversationDom();
    const scroll = dom.transcript;
    setupScrollMetrics(scroll, { clientHeight: 600, scrollHeight: 1600, scrollTop: 300, top: 0 });
    const turnsFresh = await import("../webapp/turns.js?click-test=1");
    state.detail = makeDetail([
      makeTurn(0, null, { items: [{ kind: "assistant", text: "first" }, { kind: "assistant", text: "second" }] }),
    ], 1, { status: "running" });
    turnsFresh.drawTurns();
    const [firstMsg, secondMsg] = dom.turns.querySelectorAll(".message");
    firstMsg.setAttribute("data-open", "");
    secondMsg._rectFn = () => {
      const top = firstMsg.hasAttribute("data-open") ? 244 : 200;
      return { top, bottom: top + 40, left: 0, right: 390, width: 390, height: 40 };
    };
    secondMsg.dispatchEvent(new FakeEvent("click", { bubbles: true }));
    expect(firstMsg.hasAttribute("data-open")).toBe(false);
    expect(secondMsg.hasAttribute("data-open")).toBe(true);
    // Delta is 200 - 244 = -44, so scrollTop adjusts from 300 to 256.
    expect(scroll.scrollTopWrites).toEqual([256]);
    expect(scroll.scrollTop).toBe(256);
  });
});

describe("loadOlder protections, deduplication, reachedStart, and generation cancel", () => {
  test("waits while touching and scrollTop < 0, deduplicates turns, verifies on next rAF, and handles empty response", async () => {
    const dom = buildConversationDom();
    const scroll = dom.transcript;
    scroll.scrollTopClamp = false;
    setupScrollMetrics(scroll, { clientHeight: 400, scrollHeight: 2000, scrollTop: 50, top: 0 });
    const convFresh = await import("../webapp/conversation.js?older-test=1");
    const deferred = makeDeferred();
    let mode = "page";
    rpcHandler = () => {
      if (mode === "page") return deferred.promise;
      return Promise.resolve({ turns: [], totalTurns: 5 });
    };

    const t3 = makeTurn(3, "three");
    const t4 = makeTurn(4, "four");
    state.detail = makeDetail([t4], 5, { status: "completed" });
    state.earlier = [t3];
    state.following = false;
    turnsMod.drawTurns();
    assignVerticalLayout(dom.turns, scroll, () => 200, 0);

    // Trigger loadOlder via scroll while touching.
    scroll.dispatchEvent(new FakeEvent("touchstart", { touches: [{}] }));
    scroll._scrollTop = 100;
    scroll.dispatchEvent(new FakeEvent("scroll"));
    await new Promise(r => setTimeout(r, 120));

    // Resolve RPC containing duplicate Turn 3 + new Turn 2; must NOT insert while touching.
    deferred.resolve({ turns: [makeTurn(2, "two"), makeTurn(3, "three-dup")], totalTurns: 5 });
    await new Promise(r => setTimeout(r, 80));
    expect(state.earlier.map(t => t.index)).toEqual([3]);

    // End touch, set bounce scrollTop < 0; must STILL wait.
    scroll._scrollTop = -20;
    scroll.dispatchEvent(new FakeEvent("touchend", { touches: [] }));
    await new Promise(r => setTimeout(r, 80));
    expect(state.earlier.map(t => t.index)).toEqual([3]);

    // Release bounce; now Turn 2 merges with deduped Turn 3.
    scroll._scrollTop = 100;
    await new Promise(r => setTimeout(r, 120));
    expect(state.earlier.map(t => t.index)).toEqual([2, 3]);
    expect(state.earlier[1].items[0].text).toBe("three");

    // Empty page on next request marks reachedStart and hides #older.
    mode = "empty";
    scroll._scrollTop = 0;
    scroll.dispatchEvent(new FakeEvent("scroll"));
    await new Promise(r => setTimeout(r, 180));
    expect(state.reachedStart).toBe(true);
    expect(dom.older.hidden).toBe(true);
    convFresh.resetTranscriptScroll();
  });

  test("window blur clears touching state and resetTranscriptScroll cancels stale RPC rejection", async () => {
    const dom = buildConversationDom();
    const scroll = dom.transcript;
    setupScrollMetrics(scroll, { clientHeight: 400, scrollHeight: 2000, scrollTop: 50, top: 0 });
    const convFresh = await import("../webapp/conversation.js?cancel-test=1");
    const stale = makeDeferred();
    let callCount = 0;
    rpcHandler = () => {
      callCount += 1;
      if (callCount === 1) return stale.promise;
      return Promise.resolve({ turns: [makeTurn(0, "new-zero")], totalTurns: 2 });
    };

    state.detail = makeDetail([makeTurn(1, "old-one")], 2, { key: "codex/old", threadId: "old" });
    state.earlier = [];
    state.following = false;
    turnsMod.drawTurns();
    scroll.dispatchEvent(new FakeEvent("touchstart", { touches: [{}] }));
    scroll._scrollTop = 40;
    scroll.dispatchEvent(new FakeEvent("scroll"));
    expect(callCount).toBe(1);

    // Switch thread before stale RPC rejects.
    convFresh.resetTranscriptScroll();
    state.route = "#thread=new";
    state.detail = makeDetail([makeTurn(1, "new-one")], 2, { key: "codex/new", threadId: "new" });
    state.earlier = [];
    state.following = false;
    turnsMod.drawTurns();
    stale.reject(new Error("stale failure"));
    await new Promise(r => setTimeout(r, 120));

    // New thread must NOT be blocked by stale failure's olderRetryAt.
    window.dispatchEvent(new FakeEvent("blur"));
    scroll._scrollTop = 30;
    scroll.dispatchEvent(new FakeEvent("scroll"));
    await new Promise(r => setTimeout(r, 160));
    expect(callCount).toBe(2);
    expect(state.earlier.map(t => t.index)).toEqual([0]);
  });

  test("loadOlder works while frozenTurns is active and merges older pages into frozenTurns", async () => {
    const dom = buildConversationDom();
    const scroll = dom.transcript;
    setupScrollMetrics(scroll, { clientHeight: 400, scrollHeight: 2000, scrollTop: 50, top: 0 });
    const convFresh = await import("../webapp/conversation.js?frozen-older=1");
    rpcHandler = async (method, params) => {
      if (method === "phone.detail" && params.before === 2) {
        return { turns: [makeTurn(1, "one")], totalTurns: 50 };
      }
      return { turns: [], totalTurns: 50 };
    };
    state.detail = makeDetail([makeTurn(49, "live")], 50);
    state.frozenTurns = [makeTurn(2, "two"), makeTurn(3, "three")];
    state.following = false;
    turnsMod.drawTurns();
    scroll._scrollTop = 10;
    scroll.dispatchEvent(new FakeEvent("scroll"));
    await new Promise(r => setTimeout(r, 180));
    expect(state.frozenTurns.map(t => t.index)).toEqual([1, 2, 3]);
    convFresh.resetTranscriptScroll();
  });

  test("next rAF re-verifies anchor with scrollTopDropNext layout shift and ignores programmatic scroll events", async () => {
    const dom = buildConversationDom();
    const scroll = dom.transcript;
    setupScrollMetrics(scroll, { clientHeight: 400, scrollHeight: 2000, scrollTop: 100, top: 0 });
    const convFresh = await import("../webapp/conversation.js?raf-test=1");
    rafQueue.length = 0;
    let calls = 0;
    rpcHandler = async () => {
      calls += 1;
      if (calls === 1) return { turns: [makeTurn(0, "zero")], totalTurns: 2 };
      return { turns: [], totalTurns: 2 };
    };
    state.detail = makeDetail([makeTurn(1, "one")], 2);
    state.earlier = [];
    state.following = false;
    turnsMod.drawTurns();
    const turn1 = dom.turns.children.find(n => n.dataset.index === "1:0");
    let extraShift = 0;
    const attachDynamicRect = node => {
      node._rectFn = () => {
        const hasTurn0 = dom.turns.children.some(n => n.dataset.index === "0:0");
        const top = 200 + (hasTurn0 ? 150 : 0) + extraShift - scroll.scrollTop;
        return { top, bottom: top + 300, left: 0, right: 390, width: 390, height: 300 };
      };
      for (const child of node.children) attachDynamicRect(child);
    };
    attachDynamicRect(turn1);

    // Case 1: scrollTopDropNext drops the synchronous anchor write during drawTurns().
    scroll.scrollTopDropNext = true;
    scroll.dispatchEvent(new FakeEvent("scroll"));
    await new Promise(r => setTimeout(r, 130));
    expect(scroll.scrollTopWrites).toEqual([250]);
    expect(scroll.scrollTop).toBe(100);
    expect(turn1.getBoundingClientRect().top).toBe(250);
    scroll.scrollTopWrites = [];
    flushRaf();
    expect(scroll.scrollTopWrites).toEqual([250]);
    expect(scroll.scrollTop).toBe(250);
    expect(turn1.getBoundingClientRect().top).toBe(100);
    expect(turn1.isConnected).toBe(true);

    // Case 2: Non-dropped write emits programmatic scroll event; lastScroll must stay unpolluted so rAF still corrects shift.
    convFresh.resetTranscriptScroll();
    rafQueue.length = 0;
    calls = 0;
    extraShift = 0;
    state.detail = makeDetail([makeTurn(1, "one")], 2);
    state.earlier = [];
    state.following = false;
    state.reachedStart = false;
    turnsMod.drawTurns();
    const turn1b = dom.turns.children.find(n => n.dataset.index === "1:0");
    attachDynamicRect(turn1b);
    setupScrollMetrics(scroll, { clientHeight: 400, scrollHeight: 2000, scrollTop: 100, top: 0 });
    scroll.scrollTopDropNext = false;
    scroll.dispatchEvent(new FakeEvent("scroll"));
    await new Promise(r => setTimeout(r, 130));
    expect(scroll.scrollTop).toBe(250);
    // Programmatic scroll event echoing actual scrollTop=250 must not update lastScroll.
    scroll.dispatchEvent(new FakeEvent("scroll"));
    extraShift = 20;
    scroll.scrollTopWrites = [];
    flushRaf();
    expect(scroll.scrollTopWrites).toEqual([270]);
    expect(scroll.scrollTop).toBe(270);
    expect(turn1b.getBoundingClientRect().top).toBe(100);
    convFresh.resetTranscriptScroll();
  });
});
