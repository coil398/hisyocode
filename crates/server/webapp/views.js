import { $, button, chevron, element, errorMessage, icon, iconButton, setText } from "./dom.js";
import { state } from "./session.js";
import { handleError, revoked, rpc } from "./connection.js";
import { imagePart, insertPrompt, focusPromptEnd } from "./composer.js";
import { openLaunch } from "./launch.js";
import { canPush, loadPush, togglePush } from "./push.js";
import { showPair } from "./app.js";

// These screens load on first use. A failed load is retried the next time they open.
const loaded = {};
function view(name, load) {
  return loaded[name] ??= load().catch(() => {
    delete loaded[name];
    return null;
  });
}

const settings = () => view("settings", async () => {
  const { installSettings } = await import("./settings.js");
  return installSettings({
    rpc, element, button, icon, setText, canPush, loadPush, togglePush, disconnect: showPair,
    connected: () => state.connected,
    error(problem, id) {
      if (problem === revoked) handleError(problem);
      else errorMessage(problem, id);
    },
    activeProject() {
      return state.sidebar?.projects.find(project => project.cwd === state.detail?.thread.cwd &&
        JSON.stringify(project.location) === JSON.stringify(state.detail.thread.location))?.id;
    },
  });
});

export async function syncSettings() {
  if (!loaded.settings && !(history.state?.settings && state.connected)) return;
  const sync = await settings();
  if (sync) return sync();
  if (!history.state?.settings) return;
  const { settings: _, ...previous } = history.state;
  history.replaceState(previous, "");
  errorMessage(new Error("設定を開けません"));
}

const workspace = () => view("workspace", async () => {
  const { installWorkspace } = await import("./workspace.js");
  return installWorkspace({
    rpc, element, button, chevron, icon, iconButton, state, handleError, errorMessage,
    insertReview(route, quote) {
      if (state.route !== route || !state.detail?.canSend) return;
      insertPrompt(quote);
      focusPromptEnd($("prompt"));
    },
    startFromPull(place, repository, pull) {
      const parent = state.sidebar.projects.find(row => row.cwd === place.cwd &&
        JSON.stringify(row.location) === JSON.stringify(place.location)) ||
        { ...place, id: place.cwd, name: place.cwd };
      openLaunch({
        spawnQuote: `PR #${pull.number}「${pull.title}」を確認して作業を進めてください。\n${pull.url}`,
        preferred: { ...parent, repository },
      });
    },
  });
});

async function withWorkspace(open) {
  const { route } = state;
  const files = await workspace();
  if (state.route !== route) return;
  if (files) open(files);
  else errorMessage(new Error("作業フォルダを開けません"));
}

export const openWorkspace = mode => withWorkspace(files => files.open(mode));
export const openFile = path => withWorkspace(files => files.openFile(path));

export async function openShare() {
  const share = await view("share", async () => {
    const { installShare } = await import("./share.js");
    return installShare({ rpc, element, button, icon, state, handleError, imagePart });
  });
  if (share) share.open().catch(handleError);
  else errorMessage(new Error("共有を開けません"));
}

$("open-settings").addEventListener("click", () => {
  if (history.state?.settings) return;
  history.pushState({ ...history.state, settings: true }, "");
  syncSettings();
});
