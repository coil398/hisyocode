export const providers = {
  codex: "Codex", claude: "Claude", opencode: "OpenCode",
  cursor: "Cursor", grok: "Grok", devin: "Devin", agy: "Antigravity", deepseek: "DeepSeek", sakana: "Sakana Code",
};
export const providerName = id => providers[id] || id;
export const providerId = name => ({ antigravity: "agy", "cursor-agent": "cursor", "sakana code": "sakana" })[name.toLowerCase()] || name.toLowerCase();
export const threadStatusName = thread => thread.statusLabel || "";
export const isActive = status => ["starting", "running", "waitingApproval"].includes(status);
export const target = thread => ({ key: thread.key, threadId: thread.threadId });

export const state = {
  connected: false, sidebar: null, detail: null, earlier: [], frozenTurns: null, reachedStart: false, route: "", target: null, project: null,
  marked: null, timer: null, revision: 0, drafts: new Map(), outbox: [], collapsed: new Set(), opened: new Set(), openThreads: new Map(),
  online: false, connectionSince: 0, following: true, renderedQuery: null,
};
export const wide = matchMedia("(min-width: 900px)");

const cacheKey = "hisyocode-phone-sidebar";
export const cache = { sidebar: null, opened: [], details: [] };

export function saveCache() {
  try { localStorage.setItem(cacheKey, JSON.stringify(cache)); }
  catch { /* The page still works with storage disabled or full. */ }
}

export function loadCache() {
  let saved;
  try { saved = JSON.parse(localStorage.getItem(cacheKey)); } catch { return false; }
  if (!Array.isArray(saved?.sidebar?.sections) || !Array.isArray(saved?.details)) return false;
  Object.assign(cache, saved);
  return true;
}

export function clearCache() {
  cache.sidebar = null;
  cache.opened = [];
  cache.details = [];
  try { localStorage.removeItem(cacheKey); } catch { /* Storage may be disabled. */ }
}

export function cacheDetail(detail) {
  // Keep recent transcripts available locally. Pending forms and writes need a live connection.
  const snapshot = { ...detail, approvals: [], queue: [] };
  cache.details = [snapshot, ...cache.details.filter(row => row.thread.key !== detail.thread.key)].slice(0, 5);
  if (JSON.stringify(cache.details).length > 1_000_000) {
    while (cache.details.length > 1 && JSON.stringify(cache.details).length > 1_000_000) cache.details.pop();
    while (snapshot.turns.length > 1 && JSON.stringify(snapshot).length > 1_000_000) snapshot.turns = snapshot.turns.slice(1);
    if (JSON.stringify(snapshot).length > 1_000_000) cache.details.shift();
  }
  saveCache();
}

// Cursor model ids can carry their settings: grok-4.7[context=256k,fast=true].
const modelSettings = /\[((?:[^\[\],=]+=[^\[\],=]*(?:,|(?=\])))*)\]$/;
export const plainModel = id => id?.replace(modelSettings, "");
export const modelOptions = id => Object.fromEntries((modelSettings.exec(id || "")?.[1] || "")
  .split(",").filter(Boolean).map(pair => pair.split("=")));

const launchKey = "hisyocode-phone-launch";

export function savedLaunch() {
  try { return JSON.parse(localStorage.getItem(launchKey)) || {}; } catch { return {}; }
}

export function rememberLaunch(fields) {
  try {
    const saved = savedLaunch();
    saved.provider = fields.provider;
    saved.agents ||= {};
    saved.agents[fields.provider] = {
      model: fields.model || "", effort: fields.effort || "", permissionMode: fields.permissionMode || "",
    };
    localStorage.setItem(launchKey, JSON.stringify(saved));
  } catch { /* Storage may be disabled. */ }
}
